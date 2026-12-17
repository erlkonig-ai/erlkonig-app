//! Native claimed delivery to the separately trusted Codex adapter.
//!
//! The Fac ledger owns reports and Presented receipts. The adapter owns its
//! per-delivery provider evidence. A held claim is looked up, never submitted
//! again here, including when a previous process died after turn/start.
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use faculties::{
    mcp::delivery::{Binding, DeliveryAuthority},
    orient::{
        delivery::{self, ClaimedReport, ClaimedTransport, OwnerCancel, OwnerLock},
        ledger::{DeliveryEntry, DeliveryLedger},
    },
};
use serde::{Deserialize, Serialize};
use triblespace::core::id::Id;
use zeroize::Zeroizing;

use super::{
    delivery_authority::NodeDeliveryAuthority,
    delivery_policy::{Provider, Provisioned, adapter_digest},
};

const MAX_REPORT: usize = 2 * 1024 * 1024;
const MAX_RESPONSE: usize = 16 * 1024;
const ADAPTER_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(25);
const FIRST_LOOKUP_INTERVAL: Duration = Duration::from_millis(250);
const MAX_LOOKUP_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Deliver,
    Lookup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Acknowledgement {
    Accepted,
    NotSubmitted,
    Pending,
    Held,
    /// The adapter refused this Deliver before preparing an offer: the call
    /// wrote nothing and nothing it did can be handed off. It does not say
    /// the delivery was never handed off before; only its first dispatch
    /// can show that.
    RefusedBeforePrepare,
}

/// What the first dispatch of a fresh offer came to: its initial Deliver
/// refused before preparing, or what the Deliver and its lookups resolved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Dispatched {
    RefusedBeforePrepare,
    Resolved(Acknowledgement),
}

#[derive(Serialize)]
struct Request<'a> {
    delivery: String,
    binding: String,
    workspace: String,
    persona: String,
    run: Option<String>,
    conversation: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    predecessor: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<&'a str>,
}

fn request(
    binding: &Binding,
    delivery: Id,
    report: Option<&str>,
    predecessor: bool,
) -> Result<Zeroizing<Vec<u8>>> {
    ensure!(
        !binding.conversation.is_empty()
            && binding.conversation.len() <= 4096
            && !binding.conversation.chars().any(char::is_control),
        "invalid Codex conversation binding"
    );
    if let Some(report) = report {
        ensure!(
            !report.is_empty() && report.len() <= MAX_REPORT,
            "Codex report exceeds the adapter contract"
        );
    }
    Ok(Zeroizing::new(serde_json::to_vec(&Request {
        delivery: format!("{delivery:x}"),
        binding: format!("{:x}", binding.id),
        workspace: format!("{:x}", binding.workspace),
        persona: format!("{:x}", binding.persona),
        run: binding.run.map(|id| format!("{id:x}")),
        conversation: &binding.conversation,
        predecessor: predecessor.then_some(true),
        report,
    })?))
}

fn acknowledgement(bytes: &[u8], binding: &Binding, delivery: Id) -> Result<Acknowledgement> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Response {
        delivery: String,
        binding: String,
        status: String,
        turn: Option<String>,
    }
    ensure!(
        bytes.len() <= MAX_RESPONSE,
        "Codex acknowledgement exceeds its bound"
    );
    // Struct decoding rejects duplicate keys, trailing objects and wrong types.
    let response: Response = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("malformed Codex acknowledgement; delivery remains held"))?;
    ensure!(
        response.delivery == format!("{delivery:x}")
            && response.binding == format!("{:x}", binding.id),
        "foreign Codex acknowledgement; delivery remains held"
    );
    match (response.status.as_str(), response.turn) {
        ("accepted", Some(turn))
            if !turn.trim().is_empty() && !turn.chars().any(char::is_control) =>
        {
            Ok(Acknowledgement::Accepted)
        }
        ("not_submitted", None) => Ok(Acknowledgement::NotSubmitted),
        ("pending", None) => Ok(Acknowledgement::Pending),
        ("held" | "refused", None) => Ok(Acknowledgement::Held),
        ("refused_before_prepare", None) => Ok(Acknowledgement::RefusedBeforePrepare),
        _ => bail!("unrecognized Codex acknowledgement; delivery remains held"),
    }
}

/// Own the adapter's entire process group. Every exit path kills remaining
/// descendants and waits for the direct child; cancellation cannot detach it.
struct AdapterChild(Child);
impl Drop for AdapterChild {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-(self.0.id() as i32), libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

fn nonblocking(fd: &impl AsRawFd) -> Result<()> {
    let fd = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    ensure!(
        flags >= 0 && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
        "cannot bound Codex adapter pipes"
    );
    Ok(())
}

struct Adapter {
    path: PathBuf,
    data_dir: PathBuf,
    cancel: OwnerCancel,
}
impl Adapter {
    fn call_before(
        &self,
        action: Action,
        binding: &Binding,
        delivery: Id,
        report: Option<&str>,
        deadline: Instant,
        predecessor: bool,
    ) -> Result<Acknowledgement> {
        ensure!(
            Instant::now() < deadline,
            "Codex adapter deadline expired; claim remains held"
        );
        let input = request(binding, delivery, report, predecessor)?;
        ensure!(!self.cancel.is_cancelled(), "Codex delivery cancelled");
        ensure!(
            self.path.is_absolute() && self.path.is_file() && self.data_dir.is_absolute(),
            "Codex adapter requires trusted absolute paths"
        );
        let mut command = Command::new("python3");
        command
            .arg("-IB")
            .arg(&self.path)
            .arg(match action {
                Action::Deliver => "deliver",
                Action::Lookup => "lookup",
            })
            .arg("--data-dir")
            .arg(&self.data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = AdapterChild(command.spawn().context("start trusted Codex adapter")?);
        let mut stdin = child.0.stdin.take();
        let mut stdout = child
            .0
            .stdout
            .take()
            .context("Codex adapter stdout unavailable")?;
        nonblocking(stdin.as_ref().context("Codex adapter stdin unavailable")?)?;
        nonblocking(&stdout)?;
        let mut written = 0;
        let mut output = Zeroizing::new(Vec::new());
        let mut eof = false;
        loop {
            ensure!(
                !self.cancel.is_cancelled(),
                "Codex delivery cancelled; claim remains held"
            );
            ensure!(
                Instant::now() < deadline,
                "Codex adapter timed out; claim remains held"
            );
            if let Some(pipe) = &mut stdin {
                match pipe.write(&input[written..]) {
                    Ok(0) if written < input.len() => bail!("Codex adapter closed its input"),
                    Ok(count) => written += count,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => bail!("Codex adapter input failed; claim remains held"),
                }
                if written == input.len() {
                    stdin.take();
                }
            }
            let mut chunk = [0; 4096];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(count) => {
                        ensure!(
                            output.len() + count <= MAX_RESPONSE,
                            "Codex acknowledgement exceeds its bound"
                        );
                        output.extend_from_slice(&chunk[..count]);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => bail!("Codex acknowledgement read failed; claim remains held"),
                }
            }
            if let Some(status) = child.0.try_wait()? {
                ensure!(
                    status.success() && written == input.len(),
                    "Codex adapter failed; claim remains held"
                );
                // A descendant retaining stdout is not an acknowledgement.
                if eof {
                    return acknowledgement(&output, binding, delivery);
                }
            }
            thread::sleep(POLL);
        }
    }
}

fn wait_interval(cancel: &OwnerCancel, interval: Duration) -> Result<()> {
    let next = Instant::now() + interval;
    loop {
        ensure!(
            !cancel.is_cancelled(),
            "Codex delivery cancelled; claim remains held"
        );
        let remaining = next.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(POLL));
    }
}

fn resolve_pending(
    initial: Acknowledgement,
    cancel: &OwnerCancel,
    mut lookup: impl FnMut(Instant) -> Result<Acknowledgement>,
) -> Result<Acknowledgement> {
    let mut status = initial;
    let mut interval = FIRST_LOOKUP_INTERVAL;
    while status == Acknowledgement::Pending {
        wait_interval(cancel, interval)?;
        // The adapter gets a deadline per call. A timely pending reply
        // does not predict when the provider's turn will finish.
        status = lookup(Instant::now() + ADAPTER_TIMEOUT)?;
        interval = (interval * 2).min(MAX_LOOKUP_INTERVAL);
    }
    Ok(status)
}

/// The first dispatch of a fresh offer: `initial` is its one Deliver's
/// answer, tagged here before any lookup, so no lookup's answer can stand
/// for a refusal before preparing.
fn first_dispatch(
    initial: Acknowledgement,
    cancel: &OwnerCancel,
    lookup: impl FnMut(Instant) -> Result<Acknowledgement>,
) -> Result<Dispatched> {
    if initial == Acknowledgement::RefusedBeforePrepare {
        return Ok(Dispatched::RefusedBeforePrepare);
    }
    let resolved = resolve_pending(initial, cancel, lookup)?;
    ensure!(
        resolved != Acknowledgement::RefusedBeforePrepare,
        "a lookup cannot refuse before preparing; original claim remains held"
    );
    Ok(Dispatched::Resolved(resolved))
}

/// Which answers an adapter call may give: pending only to a Spawn Agy
/// call for the current binding, and a refusal before preparing only to
/// its Deliver.
fn admissible(
    result: Acknowledgement,
    provider: Provider,
    action: Action,
    predecessor: bool,
) -> Result<()> {
    let spawn = provider == Provider::Spawn && !predecessor;
    ensure!(
        match result {
            Acknowledgement::Pending => spawn,
            Acknowledgement::RefusedBeforePrepare => spawn && action == Action::Deliver,
            _ => true,
        },
        "unrecognized adapter acknowledgement; delivery remains held"
    );
    Ok(())
}

/// What an adapter call answered, once checked again after it: an
/// admissible answer from an adapter whose identity is unchanged, for a
/// binding still authorized. A refusal before preparing stands though the
/// binding lost its grant during the call: a run's fence meets a dispatch
/// that way.
fn answered(
    result: Acknowledgement,
    provider: Provider,
    action: Action,
    predecessor: bool,
    authorized: impl FnOnce() -> Result<()>,
    adapter: impl FnOnce() -> Result<()>,
) -> Result<Acknowledgement> {
    admissible(result, provider, action, predecessor)?;
    if result != Acknowledgement::RefusedBeforePrepare {
        authorized()?;
    }
    adapter()?;
    Ok(result)
}

/// Withdraws the offer whose first dispatch the adapter refused before
/// preparing. That Deliver was the only one this offer ever had: the owner
/// gives a fresh delivery one Deliver, and pending and recovery look up.
/// Losing the owner before this leaves the claim held for lookup; a refusal
/// is never inferred.
fn withdraw_refused(
    ledger: &DeliveryLedger,
    owner: &OwnerLock,
    binding: &Binding,
    id: Id,
    adapter_sha256: Option<&str>,
) -> Result<()> {
    let hash = adapter_sha256.context(
        "a refusal before preparing is recorded only from an attested adapter; claim remains held",
    )?;
    ledger.withdraw(
        owner,
        binding,
        id,
        &format!(
            "first dispatch refused before preparing (refused_before_prepare) for binding {:x}, \
             delivery {id:x}, adapter sha256 {hash}",
            binding.id
        ),
    )
}

/// How a binding whose first dispatch was refused ends: the withdrawal,
/// and the native owner's own end, which must be only the acceptance the
/// dispatcher dropped. Any other owner failure is independent of the
/// refusal and is returned beside it, never discarded.
fn refusal_outcome<T>(id: Id, withdrawn: Result<()>, owner: Result<T>) -> Result<()> {
    let owner = match owner {
        Ok(_) => Ok(()),
        Err(error) if dropped_acceptance(&error) => Ok(()),
        Err(error) => Err(error),
    };
    match (withdrawn, owner) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(owner)) => Err(owner.context(format!(
            "the refused first dispatch of {id:x} was withdrawn; the native owner failed \
             independently"
        ))),
        (Err(withdrawn), Ok(())) => Err(withdrawn),
        (Err(withdrawn), Err(owner)) => Err(anyhow::anyhow!(
            "withdraw the refused first dispatch of {id:x}: {withdrawn:#}; the native owner \
             also failed: {owner:#}"
        )),
    }
}

/// Exactly the native owner's failed wait for the acceptance the
/// dispatcher dropped: that context directly over the closed channel and
/// nothing else, so no context naming another failure passes as it.
fn dropped_acceptance(error: &anyhow::Error) -> bool {
    let mut chain = error.chain();
    matches!(
        (chain.next(), chain.next(), chain.next()),
        (Some(context), Some(cause), None)
            if context.to_string() == "Orient complete report was not accepted for publication"
                && cause.is::<tokio::sync::oneshot::error::RecvError>()
    )
}

fn require_accepted(result: Acknowledgement) -> Result<()> {
    match result {
        Acknowledgement::Accepted => Ok(()),
        Acknowledgement::NotSubmitted => Err(delivery::KnownNotSubmitted.into()),
        Acknowledgement::Held => {
            bail!("Codex did not accept this delivery; original claim remains held")
        }
        Acknowledgement::Pending => {
            bail!("Codex delivery still pending; original claim remains held")
        }
        Acknowledgement::RefusedBeforePrepare => {
            bail!(
                "a refusal before preparing outside a first dispatch; original claim remains held"
            )
        }
    }
}

fn recover(
    ledger: &DeliveryLedger,
    binding: &Binding,
    predecessor: Option<&Binding>,
    mut reconcile: impl FnMut(&DeliveryEntry) -> Result<()>,
) -> Result<()> {
    let unresolved = ledger.unresolved()?;
    ensure!(
        unresolved.iter().all(|entry| {
            (entry.binding == *binding || predecessor == Some(&entry.binding))
                && entry.claim.observer == binding.persona
        }),
        "another binding has held deliveries; operator reconciliation required"
    );
    for entry in unresolved {
        reconcile(&entry)?;
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
struct AdapterAuthority {
    current: Option<String>,
    predecessor: Option<Binding>,
    previous: Option<(PathBuf, String)>,
}

impl AdapterAuthority {
    fn load(
        authority: &NodeDeliveryAuthority,
        policy: &Provisioned,
        binding: &Binding,
    ) -> Result<Self> {
        let (current, mut predecessor) = policy.adapter_authority(binding)?;
        let previous = if let Some(old) = authority.rotation(policy, binding)? {
            ensure!(predecessor.is_none(), "conflicting predecessor proofs");
            predecessor = Some(old.binding);
            Some((old.adapter, old.digest))
        } else {
            None
        };
        Ok(Self {
            current,
            predecessor,
            previous,
        })
    }
}

enum Resolution<'a> {
    Accepted,
    Withdraw(&'a OwnerLock),
    CheckReads(&'a OwnerLock, &'a DeliveryEntry),
}

struct Session<'a> {
    authority: &'a NodeDeliveryAuthority,
    policy: &'a Provisioned,
    binding: &'a Binding,
    ledger: &'a DeliveryLedger,
    adapter: &'a Adapter,
    proof: AdapterAuthority,
}
impl Session<'_> {
    fn authorized(&self) -> Result<()> {
        ensure!(
            !self.adapter.cancel.is_cancelled(),
            "Codex delivery cancelled"
        );
        ensure!(
            self.authority.authorizes(self.policy, self.binding)?,
            "Codex delivery binding is no longer authorized"
        );
        Ok(())
    }

    /// Only an old offer may consult its original generation. The adapter
    /// receives the original IDs and cannot be selected for a fresh deliver.
    fn checked_adapter(&self, binding: &Binding) -> Result<Adapter> {
        let mut path = &self.adapter.path;
        if let Some(expected) = &self.proof.current {
            ensure!(
                adapter_digest(&self.adapter.path)? == *expected,
                "Codex adapter identity changed; original claim remains held"
            );
        }
        if self.proof.predecessor.as_ref() == Some(binding)
            && let Some((original, digest)) = &self.proof.previous
        {
            ensure!(
                adapter_digest(original)? == *digest,
                "predecessor adapter changed; original claim remains held"
            );
            path = original;
        }
        Ok(Adapter {
            path: path.clone(),
            data_dir: self.adapter.data_dir.clone(),
            cancel: self.adapter.cancel.clone(),
        })
    }

    fn call(
        &self,
        action: Action,
        binding: &Binding,
        id: Id,
        report: Option<&str>,
        deadline: Instant,
    ) -> Result<Acknowledgement> {
        // The legacy adapter takes this lock itself. The Spawn adapter owns
        // its per-offer lock, so the node fences grant rotation at dispatch.
        let _grant = (self.policy.provider == Provider::Spawn)
            .then(|| self.grant_lock(deadline))
            .transpose()?;
        self.authorized()?;
        let adapter = self.checked_adapter(binding)?;
        let predecessor = binding != self.binding;
        ensure!(
            !predecessor
                || (action == Action::Lookup
                    && report.is_none()
                    && self.proof.predecessor.as_ref() == Some(binding)),
            "Codex adapter request does not match the authorized predecessor"
        );
        let result = adapter.call_before(action, binding, id, report, deadline, predecessor)?;
        answered(
            result,
            self.policy.provider,
            action,
            predecessor,
            || self.authorized(),
            || self.checked_adapter(binding).map(|_| ()),
        )
    }

    fn resolve(
        &self,
        action: Action,
        binding: &Binding,
        id: Id,
        report: Option<&str>,
    ) -> Result<Acknowledgement> {
        let initial = self.call(
            action,
            binding,
            id,
            report,
            Instant::now() + ADAPTER_TIMEOUT,
        )?;
        resolve_pending(initial, &self.adapter.cancel, |deadline| {
            self.call(Action::Lookup, binding, id, None, deadline)
        })
    }

    /// The first dispatch of a fresh offer to this binding: one Deliver,
    /// then lookups while it is pending.
    fn deliver(&self, id: Id, report: &str) -> Result<Dispatched> {
        let initial = self.call(
            Action::Deliver,
            self.binding,
            id,
            Some(report),
            Instant::now() + ADAPTER_TIMEOUT,
        )?;
        first_dispatch(initial, &self.adapter.cancel, |deadline| {
            self.call(Action::Lookup, self.binding, id, None, deadline)
        })
    }

    fn grant_lock(&self, deadline: Instant) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.policy.dir.join("delivery-grant.lock"))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o777 == 0o600
                && metadata.nlink() == 1,
            "Codex grant lock is not a private regular file"
        );
        loop {
            ensure!(
                !self.adapter.cancel.is_cancelled() && Instant::now() < deadline,
                "delivery grant lock cancelled or timed out; claim remains held"
            );
            match file.try_lock_shared() {
                Ok(()) => return Ok(file),
                Err(std::fs::TryLockError::WouldBlock) => thread::sleep(POLL),
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
    }

    fn confirm(&self, offered: &Binding, id: Id, resolution: Resolution<'_>) -> Result<()> {
        let _grant = self.grant_lock(Instant::now() + ADAPTER_TIMEOUT)?;
        self.authorized()?;
        self.checked_adapter(offered)?;
        let proof = AdapterAuthority::load(self.authority, self.policy, self.binding)?;
        ensure!(
            proof == self.proof
                && ((offered == self.binding && matches!(resolution, Resolution::Accepted))
                    || proof.predecessor.as_ref() == Some(offered)),
            "Codex reconciliation no longer authorized; original claim remains held"
        );
        let orient = self.authority.open(self.binding)?;
        if let Resolution::CheckReads(owner, entry) = resolution {
            ensure!(
                entry.binding == *offered
                    && entry.delivery == id
                    && offered.workspace == self.binding.workspace
                    && offered.persona == self.binding.persona
                    && self.policy.provider == Provider::Spawn
                    && proof.current.is_some(),
                "read recovery requires the attested predecessor on this workspace"
            );
            let handoff = self.authority.handoff(self.policy)?;
            self.ledger
                .finish_read_messages(owner, entry, &orient, || {
                    handoff.finish_read_messages(
                        self.binding.run.context("missing successor run")?,
                        offered.id,
                        id,
                        offered.run.context("missing predecessor run")?,
                        &offered.conversation,
                        &entry.report,
                    )
                })?;
        } else if let Resolution::Withdraw(owner) = resolution {
            let hash = proof
                .previous
                .map(|(_, digest)| digest)
                .or(proof.current)
                .context("withdrawal requires an attested Codex adapter")?;
            self.ledger.withdraw(owner, offered, id, &format!(
                "predecessor lookup acknowledged not_submitted for binding {:x}, delivery {id:x}, adapter sha256 {hash}",
                offered.id
            ))?;
        } else {
            // The ledger uses the predecessor tuple and the original claim.
            // Orient independently verifies the selected receipt collection.
            self.ledger
                .settle(offered, id, |claim| orient.present(claim))?;
        }
        Ok(())
    }
}

type Pending = (ClaimedReport, tokio::sync::oneshot::Sender<()>);

/// A single transient handoff, not another report store. The native callback
/// runs under its storage guard: it may neither wait for Python nor reopen the
/// Faculty to confirm. The durable ledger remains the only recovery state.
struct Transport<'a> {
    binding: &'a Binding,
    authorized: &'a dyn Fn() -> Result<()>,
    pending: SyncSender<Pending>,
}
impl ClaimedTransport for Transport<'_> {
    fn admit(&mut self, report: &ClaimedReport) -> Result<()> {
        (self.authorized)()?;
        request(self.binding, report.delivery, Some(&report.report), false)?;
        Ok(())
    }
    fn send(&mut self, report: ClaimedReport) -> Result<tokio::sync::oneshot::Receiver<()>> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.pending.try_send((report, sender)).map_err(|_| {
            anyhow::anyhow!("Codex dispatch unavailable; original claim remains held")
        })?;
        Ok(receiver)
    }
}

/// Dispatches each fresh offer once. Stops with the offer whose first
/// dispatch was refused before preparing, for its owner to withdraw.
fn dispatch_pending(pending: Receiver<Pending>, session: &Session<'_>) -> Result<Option<Id>> {
    while !session.adapter.cancel.is_cancelled() {
        let (report, accepted) = match pending.recv_timeout(POLL) {
            Ok(report) => report,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
        };
        session.authorized()?;
        match session.deliver(report.delivery, &report.report)? {
            // Acceptance is dropped: the native owner stops and its claim
            // waits for the withdrawal.
            Dispatched::RefusedBeforePrepare => return Ok(Some(report.delivery)),
            Dispatched::Resolved(ack) => require_accepted(ack)?,
        }
        session.confirm(session.binding, report.delivery, Resolution::Accepted)?;
        // Only a checked adapter acknowledgement AND the original native
        // receipt settlement can release the owner to select another report.
        let _ = accepted.send(());
    }
    Ok(None)
}

pub(super) fn run_binding(
    authority: &NodeDeliveryAuthority,
    policy: &Provisioned,
    binding: &Binding,
    cancel: OwnerCancel,
    waiting: impl Fn(Option<Id>),
) -> Result<()> {
    let orient = authority.open(binding)?;
    let orient = if authority.addressed_only(policy, binding)? {
        orient.with_addressed_messages_only()
    } else {
        orient
    };
    let ledger = DeliveryLedger::open(&policy.owner_dir, orient.pile_path(), binding.persona)?;
    let adapter = Adapter {
        path: policy
            .adapter
            .clone()
            .context("Codex policy has no trusted adapter")?,
        data_dir: policy.dir.clone(),
        cancel: cancel.clone(),
    };
    let proof = AdapterAuthority::load(authority, policy, binding)?;
    let session = Session {
        authority,
        policy,
        binding,
        ledger: &ledger,
        adapter: &adapter,
        proof,
    };
    {
        let owner = OwnerLock::acquire(&policy.owner_dir, orient.pile_path(), binding.persona)?;
        session.authorized()?;
        recover(
            &ledger,
            binding,
            session.proof.predecessor.as_ref(),
            |entry| {
                ensure!(
                    entry.claim.collection.raw == policy.receipt_root,
                    "held Codex delivery belongs to another receipt collection"
                );
                let ack = session.resolve(Action::Lookup, &entry.binding, entry.delivery, None)?;
                let predecessor = session.proof.predecessor.as_ref() == Some(&entry.binding);
                let resolution = match ack {
                    Acknowledgement::NotSubmitted if predecessor => Resolution::Withdraw(&owner),
                    Acknowledgement::Held
                        if predecessor
                            && policy.parented
                            && entry.claim.messages_only
                            && !entry.claim.events.is_empty()
                            && entry.claim.habits.is_empty() =>
                    {
                        // A successor can acknowledge the envelope after its
                        // worker starts. Keep the hold visible while waiting,
                        // without holding the grant or calling the adapter again.
                        let mut interval = FIRST_LOOKUP_INTERVAL;
                        while !orient.messages_read(&entry.claim)? {
                            waiting(Some(entry.delivery));
                            wait_interval(&cancel, interval)?;
                            interval = (interval * 2).min(MAX_LOOKUP_INTERVAL);
                            session.authorized()?;
                            let current = ledger
                                .get(entry.delivery)?
                                .context("missing held delivery")?;
                            if current != *entry {
                                ensure!(
                                    current.binding == entry.binding
                                        && current.claim == entry.claim
                                        && current.report == entry.report
                                        && current.state
                                            != faculties::orient::ledger::DeliveryState::Offered,
                                    "held delivery changed while awaiting acknowledgements"
                                );
                                // An operator independently resolved this exact offer.
                                waiting(None);
                                return Ok(());
                            }
                        }
                        waiting(None);
                        Resolution::CheckReads(&owner, entry)
                    }
                    _ => {
                        require_accepted(ack)?;
                        Resolution::Accepted
                    }
                };
                session.confirm(&entry.binding, entry.delivery, resolution)
            },
        )?;
    }
    // The native API acquires the same owner lock itself. A competing owner
    // winning this handoff only causes OwnerBusy, never parallel dispatch.
    thread::scope(|scope| {
        let (pending, receiver) = mpsc::sync_channel(1);
        let authorized = || session.authorized();
        let mut transport = Transport {
            binding,
            authorized: &authorized,
            pending,
        };
        struct StopDispatch(OwnerCancel);
        impl Drop for StopDispatch {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        // Keep the native owner lock until the adapter has settled, even on
        // cancellation. A new receiver must not race a still-running child.
        let native_cancel = OwnerCancel::new();
        let dispatcher = scope.spawn({
            let native_cancel = native_cancel.clone();
            let session = &session;
            move || {
                let _stop_native = StopDispatch(native_cancel);
                dispatch_pending(receiver, session)
            }
        });
        // Also cancel on unwinding, before the scoped thread is joined.
        let stop = StopDispatch(cancel.clone());
        let outcome = delivery::run_claimed_owner(
            &orient,
            binding,
            &ledger,
            &mut transport,
            &delivery::OwnerOptions {
                poll_interval: Duration::from_millis(250),
                run_for: None,
                evaluate_habits: policy.trusted_habit_root.is_some(),
                habit_root: policy
                    .trusted_habit_root
                    .map(triblespace::core::collection::records::CollectionHandle::new),
            },
            &policy.owner_dir,
            delivery::OwnerStop::Cancel(native_cancel),
        );
        drop(transport);
        drop(stop);
        // Keep the specific adapter failure (including KnownNotSubmitted)
        // rather than replacing it with the owner's dropped-acceptance error.
        let refused = dispatcher
            .join()
            .map_err(|_| anyhow::anyhow!("Codex dispatch worker panicked"))??;
        if let Some(id) = refused {
            // The native owner has returned and released the owner lock.
            let withdrawn =
                OwnerLock::acquire(&policy.owner_dir, orient.pile_path(), binding.persona)
                    .and_then(|owner| {
                        withdraw_refused(
                            &ledger,
                            &owner,
                            binding,
                            id,
                            session.proof.current.as_deref(),
                        )
                    });
            return refusal_outcome(id, withdrawn, outcome);
        }
        outcome.map(|_| ())
    })
}

#[cfg(test)]
mod tests;
