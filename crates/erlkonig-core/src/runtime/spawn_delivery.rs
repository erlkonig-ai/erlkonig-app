//! The node's own delivery for the fed children it parents (contract v0,
//! goal fd6af1f2). The node owns each child's process and notifications, so
//! no launch script provisions or binds for it.
//!
//! At commit the node provisions the child's `spawn` profile from what it
//! holds itself: its own signer, the zooid workspace it serves, that
//! workspace's Orient receipt route, the persona the committed run speaks
//! as, an adapter that runs the `zooid` of the tool generation the node
//! launches from, and the node's pause. Nothing a declaration or a child
//! writes grants any of it. The run's claimed feeder tells the node the
//! conversation the run's own provider named, and the node binds it: only the
//! run it committed, replacing only the binding saved at that commit, and
//! publishing the grant under the run's custody, so before its fence or not
//! at all. At the run's end, before its fence, the node retires the
//! profile; only a successor's own bind resumes it, so a dead run's grant
//! is never active.
use super::delivery_policy::{ADAPTER_SWITCH, GRANT_LOCK, POLICY, PROFILES, Provisioned};
use super::parented_runs::{Issued, ParentedRuns, Rotation};
use crate::{paths::ensure_private_dir, status::write_atomic};
use anyhow::{Context, Result, bail, ensure};
use faculties::spawn::Provider;
use faculties::spawn::handoff::{Handoff, RECIPIENT_FILE};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, MutexGuard},
    time::{Duration, Instant},
};
use triblespace::core::id::Id;

const ADAPTERS: &str = "spawn-agy-adapters";
/// A profile's own pause: its bound run ended. Only a successor's bind
/// lifts it.
const RETIRED: &str = "retired";
/// How long the node waits for a bind or a dispatch to release a grant's
/// lock before it retires or provisions the profile.
const GRANT_WAIT: Duration = Duration::from_secs(10);
/// The operator's pause for every profile this node provisions.
pub(super) const PAUSED: &str = "spawn-agy-delivery.paused";

/// Where the receipt route of the node's zooid workspace is read from.
pub(super) type ReceiptRoot = Box<dyn Fn() -> Result<[u8; 32]> + Send + Sync>;

pub(super) struct SpawnDelivery {
    /// Each child's committed run, until it ends, shared with selection.
    runs: Arc<ParentedRuns>,
    data: PathBuf,
    pile: PathBuf,
    signer: [u8; 32],
    workspace: Id,
    state_dir: PathBuf,
    receipt_root: ReceiptRoot,
}

/// The executable a zooid's launch runs as `tool`: an absolute path as it
/// is, otherwise the first executable file named so on the launch's PATH,
/// which starts with the node's own build. Its target, so a later
/// activation of another generation changes nothing already provisioned.
pub(super) fn resolve_tool(tool: &str, path: &str) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let named = Path::new(tool);
    let candidates: Vec<PathBuf> = if named.is_absolute() {
        vec![named.to_owned()]
    } else {
        ensure!(
            named.components().count() == 1,
            "{tool} is neither absolute nor a plain name"
        );
        path.split(':')
            .filter(|dir| Path::new(dir).is_absolute())
            .map(|dir| Path::new(dir).join(tool))
            .collect()
    };
    for candidate in candidates {
        let Ok(target) = fs::canonicalize(&candidate) else {
            continue;
        };
        let Ok(metadata) = fs::metadata(&target) else {
            continue;
        };
        if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 {
            return Ok(target);
        }
    }
    bail!("no executable {tool} on the launch path {path}")
}

/// The profile's grant lock, held exclusively: a bind or a dispatch holds
/// it briefly, so it is waited for, up to [`GRANT_WAIT`].
fn grant_lock(dir: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(GRANT_LOCK))?;
    let deadline = Instant::now() + GRANT_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(fs::TryLockError::WouldBlock) => bail!(
                "the delivery grant of {} stayed locked for {}s",
                dir.display(),
                GRANT_WAIT.as_secs()
            ),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

/// A committed child the node provisions for.
pub(super) struct Child<'a> {
    /// Absolute executable already selected for this run’s inbox hook.
    pub(super) zooid: &'a Path,
    /// Optional leading subcommand arguments inserted after `zooid` (for
    /// example `["zooid"]` when `zooid` is the running `erlkonig` binary).
    pub(super) zooid_args: &'a [String],
    pub(super) name: &'a str,
    /// The committed run: its bind compares against the binding current
    /// when it was committed.
    pub(super) run: Id,
    pub(super) persona: Id,
    pub(super) provider: Provider,
    /// Stable provider root, so a successor can also look up its predecessor.
    /// Faculties alone locates and interprets the conversation's transcript.
    pub(super) transcript_root: &'a Path,
    pub(super) addressed_only: bool,
}

impl SpawnDelivery {
    pub(super) fn new(
        data: &Path,
        pile: &Path,
        signer: [u8; 32],
        workspace: Id,
        state_dir: &Path,
        receipt_root: ReceiptRoot,
        runs: Arc<ParentedRuns>,
    ) -> Result<Self> {
        ensure!(
            data.is_absolute() && state_dir.is_absolute(),
            "node-owned delivery needs absolute paths"
        );
        runs.serve(state_dir)?;
        Ok(Self {
            runs,
            data: data.to_owned(),
            pile: pile.to_owned(),
            signer,
            workspace,
            state_dir: state_dir.to_owned(),
            receipt_root,
        })
    }

    fn profile(&self, name: &str) -> PathBuf {
        self.data.join(PROFILES).join(name)
    }

    fn issued(&self) -> Result<MutexGuard<'_, HashMap<String, Issued>>> {
        self.runs.issued()
    }

    /// The adapter shim: it execs this node's own `zooid delivery-adapter`,
    /// passing arguments, input and output unchanged. Kept by content and
    /// written once, so its SHA-256, recorded on each grant, names it.
    fn adapter(&self, zooid: &Path, zooid_args: &[String]) -> Result<PathBuf> {
        ensure!(
            zooid.is_absolute(),
            "the launch needs an absolute zooid path"
        );
        let zooid = zooid.to_str().context("the zooid path is not UTF-8")?;
        let text = if zooid_args.is_empty() {
            format!(
                "# Trusted adapter for the node's spawn-agy delivery profiles: the\n\
                 # node's own zooid's delivery-adapter, arguments and streams unchanged.\n\
                 import os\n\
                 import sys\n\
                 ZOOID = {}\n\
                 os.execv(ZOOID, [ZOOID, \"delivery-adapter\", *sys.argv[1:]])\n",
                serde_json::to_string(zooid)?
            )
        } else {
            format!(
                "# Trusted adapter for the node's spawn-agy delivery profiles: the\n\
                 # node's own embedded zooid delivery-adapter, arguments and streams unchanged.\n\
                 import os\n\
                 import sys\n\
                 ZOOID = {}\n\
                 ZOOID_ARGS = {}\n\
                 os.execv(ZOOID, [ZOOID, *ZOOID_ARGS, \"delivery-adapter\", *sys.argv[1:]])\n",
                serde_json::to_string(zooid)?,
                serde_json::to_string(zooid_args)?
            )
        };
        let digest = hex::encode(Sha256::digest(text.as_bytes()));
        let dir = self.data.join(ADAPTERS);
        ensure_private_dir(&dir)?;
        let path = dir.join(format!("{}.py", &digest[..32]));
        match fs::read(&path) {
            Ok(bytes) if bytes == text.as_bytes() => {}
            Ok(_) => bail!("the adapter shim {} was changed", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                write_atomic(&path, text.as_bytes())?
            }
            Err(error) => return Err(error).context(format!("read {}", path.display())),
        }
        Ok(path)
    }

    /// Provision `child`'s profile; its path. The binding saved now is the
    /// one its run replaces. A profile its predecessor's end retired stays
    /// retired until the run binds.
    pub(super) fn provision(&self, child: &Child) -> Result<PathBuf> {
        faculties::spawn::require_zooid_name(child.name)?;
        ensure!(
            child.transcript_root.is_absolute(),
            "the provider transcript root must be absolute"
        );
        let mut recipient = serde_json::json!({
            "zooid": child.name,
            "state_dir": self.state_dir,
        });
        match child.provider {
            Provider::Agy => {
                // Absence means Agy in both the current adapter and Step 2a.
                // Keep existing node/adapter generations interoperable.
                recipient["agy_home"] = serde_json::to_value(child.transcript_root)?;
            }
            Provider::Claude => {
                recipient["provider"] = "claude".into();
                recipient["claude_projects"] = serde_json::to_value(child.transcript_root)?;
            }
            Provider::Codex => {
                recipient["provider"] = "codex".into();
            }
            provider => bail!("claimed delivery has no recipient locator for {provider:?}"),
        }
        let recipient = serde_json::to_vec(&recipient)?;
        let receipt_root = (self.receipt_root)()?;
        ensure_private_dir(&self.data.join(PROFILES))?;
        let dir = self.profile(child.name);
        ensure_private_dir(&dir)?;
        let owner = self.data.join("orient");
        ensure_private_dir(&owner)?;
        let mut policy = serde_json::json!({
            "provider": "spawn",
            "expected_signer": hex::encode(self.signer),
            "workspace": format!("{:x}", self.workspace),
            "persona": format!("{:x}", child.persona),
            "receipt_root": hex::encode(receipt_root),
            "owner_dir": owner,
            "pause_files": [self.data.join(PAUSED), dir.join(RETIRED)],
            "adapter": self.adapter(child.zooid, child.zooid_args)?,
            "parented": true,
        });
        let _lock = grant_lock(&dir)?;
        let bytes = serde_json::to_vec(&policy)?;
        let rotation = self.rotation(&dir, &mut policy, &bytes, &recipient)?;
        for (file, bytes) in [(POLICY, bytes), (RECIPIENT_FILE, recipient)] {
            let path = dir.join(file);
            // The same policy keeps its digest, so its grant stays authorized.
            match fs::read(&path) {
                Ok(old) if old == bytes => continue,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context(format!("read {}", path.display())),
            }
            write_atomic(&path, &bytes)?;
        }
        let policy = Provisioned::load(&dir, Some(self.signer))?
            .context("the provisioned delivery profile does not load")?;
        let predecessor = policy.saved_binding()?;
        self.issued()?.insert(
            child.name.to_owned(),
            Issued {
                run: child.run,
                addressed_only: child.addressed_only,
                predecessor,
                rotation,
            },
        );
        Ok(dir)
    }

    /// Under the grant lock, before replacing the old policy. Neither a
    /// provider change nor an unrelated policy edit grants this exception.
    fn rotation(
        &self,
        dir: &Path,
        next: &mut serde_json::Value,
        bytes: &[u8],
        recipient: &[u8],
    ) -> Result<Option<Rotation>> {
        let Some(old) = Provisioned::load(dir, None)? else {
            return Ok(None);
        };
        let policy: [u8; 32] = Sha256::digest(bytes).into();
        match fs::read(dir.join(RECIPIENT_FILE)) {
            Ok(saved) if saved == recipient => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let Some((binding, digest, transition)) = old.prior_adapter(policy, recipient)? else {
            return Ok(None);
        };
        let mut hash = [0; 32];
        hex::decode_to_slice(&digest, &mut hash)?;
        ensure!(
            hex::encode(hash) == digest,
            "invalid previous adapter digest"
        );
        let adapter = self
            .data
            .join(ADAPTERS)
            .join(format!("{}.py", &digest[..32]));
        if policy != old.digest {
            next["adapter"] = serde_json::to_value(&adapter)?;
            if Sha256::digest(serde_json::to_vec(next)?)[..] != old.digest {
                return Ok(None);
            }
            // Persist the check before replacing the policy. Binding a
            // successor changes the grant and invalidates this digest.
            write_atomic(&dir.join(ADAPTER_SWITCH), &transition)?;
            fs::File::open(dir)?.sync_all()?;
        }
        Ok(Some(Rotation {
            policy,
            binding,
            adapter,
            digest,
        }))
    }

    /// Bind run `run` of `name` to `conversation`, as its claimed feeder
    /// told it. Only the run this node committed binds, against the binding
    /// saved at its commit, and only until its end. Its grant is published
    /// under the grant's lock and then the run's custody lock, the order
    /// dispatch takes them in: a fenced run, or one whose successor took
    /// custody, binds nothing.
    pub(super) fn bind(&self, name: &str, run: Id, conversation: &str) -> Result<Id> {
        self.bind_inner(name, run, conversation, || {})
    }

    /// [`Self::bind`], `pause` run between its custody check and its grant's
    /// publication (tests interleave a fence there).
    fn bind_inner(
        &self,
        name: &str,
        run: Id,
        conversation: &str,
        pause: impl FnOnce(),
    ) -> Result<Id> {
        let Issued {
            run: committed,
            predecessor,
            ..
        } = self
            .issued()?
            .get(name)
            .cloned()
            .with_context(|| format!("no run of {name} is committed here; nothing is bound"))?;
        ensure!(
            committed == run,
            "run {run:x} of {name} is not its committed run {committed:x}; nothing is bound"
        );
        let dir = self.profile(name);
        let policy = Provisioned::load(&dir, Some(self.signer))?
            .with_context(|| format!("{name} has no delivery profile"))?;
        let handoff = Handoff::new(&self.state_dir, name);
        // The last handoff names the only delivery that can still need
        // the older grant. Check the ledger: settled sidecars persist too.
        let pending = match handoff.offer()? {
            Some(offer) if Some(offer.binding) != predecessor => {
                use faculties::orient::ledger::{DeliveryLedger, DeliveryState};
                DeliveryLedger::open(&policy.owner_dir, &self.pile, policy.persona)?
                    .get(offer.delivery)?
                    .filter(|e| e.state == DeliveryState::Offered && e.binding.id == offer.binding)
                    .map(|e| e.binding)
            }
            _ => None,
        };
        policy.bind_run(conversation, run, predecessor, pending.as_ref(), &dir.join(RETIRED), |publish| {
            let published = handoff.while_in_custody(run, || {
                pause();
                ensure!(
                    self.issued()?.get(name).is_some_and(|issued| issued.run == run),
                    "run {run:x} of {name} has ended; nothing is bound"
                );
                publish()
            })?;
            published.with_context(|| {
                format!("run {run:x} of {name} does not hold custody of its offers; nothing is bound")
            })?
        })
    }

    /// Run `run` of `name` ends; the node calls this before the run's
    /// fence. Under the grant's lock, so a bind in progress publishes first,
    /// the profile is retired and the run forgotten: it binds nothing more,
    /// and its grant is not active once it is dead. The grant, the ledger
    /// and the predecessor's evidence stay; the successor's own bind
    /// resumes the profile. An end of a run whose successor is already
    /// committed retires nothing.
    pub(super) fn end(&self, name: &str, run: Id) -> Result<()> {
        let dir = self.profile(name);
        let lock = if dir.join(POLICY).exists() {
            Some(grant_lock(&dir)?)
        } else {
            None
        };
        let mut issued = self.issued()?;
        if issued.get(name).is_some_and(|issued| issued.run != run) {
            return Ok(());
        }
        if lock.is_some() {
            write_atomic(&dir.join(RETIRED), b"")?;
            fs::File::open(&dir)?.sync_all()?;
        }
        issued.remove(name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use faculties::spawn::handoff::{Answer, Offer, OfferState, Path as OfferPath};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use triblespace::core::id::genid;

    struct Node {
        _temp: tempfile::TempDir,
        data: PathBuf,
        state: PathBuf,
        zooid: PathBuf,
        home: PathBuf,
        signer: [u8; 32],
        workspace: Id,
        persona: Id,
        /// This node process's committed runs.
        runs: Arc<ParentedRuns>,
    }

    fn node() -> Node {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let data = root.join("data");
        let state = root.join("state");
        let tools = root.join("tools");
        for dir in [&data, &state, &tools] {
            ensure_private_dir(dir).unwrap();
        }
        let zooid = tools.join("zooid");
        fs::write(&zooid, "#!/bin/sh\n").unwrap();
        Node {
            data,
            state,
            home: root.join("home").join("agy"),
            zooid,
            signer: [3; 32],
            workspace: *genid(),
            persona: *genid(),
            runs: Arc::default(),
            _temp: temp,
        }
    }

    fn delivery(node: &Node) -> SpawnDelivery {
        delivery_in(node, node.runs.clone())
    }

    /// The node's delivery in a process whose committed runs are `runs`.
    fn delivery_in(node: &Node, runs: Arc<ParentedRuns>) -> SpawnDelivery {
        SpawnDelivery::new(
            &node.data,
            &node.data,
            node.signer,
            node.workspace,
            &node.state,
            Box::new(|| Ok([7; 32])),
            runs,
        )
        .unwrap()
    }

    /// What `runs` selects of `name`'s profile: its binding and run.
    fn selected(runs: &ParentedRuns, node: &Node, name: &str) -> Option<(Id, Option<Id>)> {
        runs.selects(&profile(node, name))
            .unwrap()
            .map(|identity| (identity.binding, identity.run))
    }

    fn child<'a>(node: &'a Node, name: &'a str, run: Id) -> Child<'a> {
        Child {
            zooid: &node.zooid,
            zooid_args: &[],
            name,
            run,
            persona: node.persona,
            provider: Provider::Agy,
            addressed_only: false,
            transcript_root: &node.home,
        }
    }

    fn profile(node: &Node, name: &str) -> Provisioned {
        let dir = node.data.join(PROFILES).join(name);
        Provisioned::load(&dir, Some(node.signer)).unwrap().unwrap()
    }

    #[test]
    fn a_second_restart_keeps_the_binding_that_still_has_news() {
        use faculties::orient::{
            PresentationClaim,
            ledger::{DeliveryEntry, DeliveryLedger, DeliveryState},
        };
        use triblespace::core::collection::records::CollectionHandle;
        let node = node();
        let name = "fed-restart";
        let delivery = delivery(&node);
        let handoff = Handoff::new(&node.state, name);
        let bind = |run, conversation| {
            delivery.provision(&child(&node, name, run)).unwrap();
            handoff.open(run, 0).unwrap();
            delivery.bind(name, run, conversation).unwrap();
            let policy = profile(&node, name);
            let current = policy.current().unwrap().unwrap().into();
            let (_, previous) = policy.adapter_authority(&current).unwrap();
            (current, previous)
        };
        let end = |run| {
            delivery.end(name, run).unwrap();
            handoff.close(run).unwrap();
        };
        let first = *genid();
        let (original, _) = bind(first, "c-old");
        let offer = late_offer(original.id, first);
        let ledger =
            DeliveryLedger::open(&node.data.join("orient"), &node.data, node.persona).unwrap();
        ledger
            .offer(&DeliveryEntry {
                delivery: offer.delivery,
                binding: original.clone(),
                claim: PresentationClaim {
                    messages_only: false,
                    observer: node.persona,
                    collection: CollectionHandle::new([7; 32]),
                    events: vec![*genid()],
                    habits: vec![],
                },
                report: offer.report.clone(),
                claimed_at: 1,
                state: DeliveryState::Offered,
                withdrawal: None,
            })
            .unwrap();
        handoff.deliver(offer.clone()).unwrap();
        end(first);
        let second = *genid();
        assert_eq!(bind(second, "middle").1.as_ref(), Some(&original));
        end(second);
        let third = *genid();
        let (current, previous) = bind(third, "third");
        assert_eq!(previous.as_ref(), Some(&original));
        assert_eq!(
            handoff
                .lookup(original.id, offer.delivery, true, |_| unreachable!())
                .unwrap(),
            Answer::NotSubmitted
        );
        ledger.release(&original, offer.delivery).unwrap();
        end(third);
        // No unresolved delivery: the stale sidecar cannot keep the old grant.
        assert_eq!(bind(*genid(), "fourth").1, Some(current));
    }

    #[test]
    fn a_claude_successor_keeps_the_provider_root_and_binds_its_own_session() {
        let node = node();
        let delivery = delivery(&node);
        let projects = node.home.parent().unwrap().join("claude-projects");
        let name = "fed-claude";
        let child = |run| Child {
            zooid: &node.zooid,
            zooid_args: &[],
            name,
            run,
            persona: node.persona,
            provider: Provider::Claude,
            addressed_only: false,
            transcript_root: &projects,
        };
        let run = *genid();
        let dir = delivery.provision(&child(run)).unwrap();
        // The node forwards Step 2a's metadata without inferring a JSONL
        // filename or interpreting its contents. Claude evidence lookup
        // is gated in Faculties, where that provider's parser lives.
        let before = fs::read(dir.join(RECIPIENT_FILE)).unwrap();
        let metadata: serde_json::Value = serde_json::from_slice(&before).unwrap();
        assert_eq!(metadata["zooid"], name);
        assert_eq!(metadata["state_dir"], node.state.to_str().unwrap());
        assert_eq!(metadata["provider"], "claude");
        assert_eq!(metadata["claude_projects"], projects.to_str().unwrap());
        assert!(metadata.get("agy_home").is_none());
        let handoff = Handoff::new(&node.state, name);
        handoff.open(run, 0).unwrap();
        let old = delivery
            .bind(name, run, "00000000-0000-4000-8000-000000000001")
            .unwrap();
        delivery.end(name, run).unwrap();
        handoff.close(run).unwrap();
        let next = *genid();
        delivery.provision(&child(next)).unwrap();
        assert_eq!(fs::read(dir.join(RECIPIENT_FILE)).unwrap(), before);
        handoff.open(next, 0).unwrap();
        let new = delivery
            .bind(name, next, "00000000-0000-4000-8000-000000000002")
            .unwrap();
        let policy = profile(&node, name);
        let current = node.runs.selects(&policy).unwrap().unwrap();
        assert_eq!(current.binding, new);
        assert_eq!(current.run, Some(next));
        let (_, predecessor) = policy.adapter_authority(&current.into()).unwrap();
        assert_eq!(predecessor.unwrap().id, old);
    }

    #[test]
    fn codex_provision_and_adapter_share_one_rollout_evidence_contract() {
        use faculties::spawn::handoff::{self, Call, Recipient, Transcripts};
        use std::io::Write;
        let node = node();
        let delivery = delivery(&node);
        let name = "fed-codex";
        let run = *genid();
        let conversation = "11111111-2222-4333-8444-555555555555";
        let dir = delivery
            .provision(&Child {
                zooid: &node.zooid,
            zooid_args: &[],
                name,
                run,
                persona: node.persona,
                provider: Provider::Codex,
                addressed_only: false,
                transcript_root: &node.state,
            })
            .unwrap();
        let recipient = Recipient::load(&dir).unwrap();
        assert_eq!(recipient.transcripts, Transcripts::Codex);
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join(RECIPIENT_FILE)).unwrap()).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 3);
        assert!(value.get("agy_home").is_none());
        assert!(value.get("claude_projects").is_none());
        let handoff = Handoff::new(&node.state, name);
        handoff.open(run, 0).unwrap();
        let binding = delivery.bind(name, run, conversation).unwrap();
        let offer = *genid();
        let mut wire = serde_json::json!({"delivery":format!("{offer:x}"),
            "binding":format!("{binding:x}"), "workspace":format!("{:x}",node.workspace),
            "persona":format!("{:x}",node.persona), "run":format!("{run:x}"),
            "conversation":conversation, "report":"scripted news"});
        assert_eq!(
            handoff::answer(
                &recipient,
                Call::Deliver,
                &serde_json::to_vec(&wire).unwrap()
            )
            .unwrap()["status"],
            "pending"
        );
        wire.as_object_mut().unwrap().remove("report");
        let lookup = || {
            handoff::answer(
                &recipient,
                Call::Lookup,
                &serde_json::to_vec(&wire).unwrap(),
            )
            .unwrap()
        };
        let roll = node.state.join(format!(
            "{name}.{run:x}.codex/sessions/2026/12/12/rollout-test-{conversation}.jsonl"
        ));
        fs::create_dir_all(roll.parent().unwrap()).unwrap();
        let user = |text: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type":"response_item","payload":{
            "type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
            )
        };
        let assistant = format!(
            "{}\n",
            serde_json::json!({"type":"response_item","payload":{
            "type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}})
        );
        // An older occurrence cannot settle this handoff.
        fs::write(
            &roll,
            format!("{}{assistant}", user(&handoff::delivery_line(offer))),
        )
        .unwrap();
        let from = fs::metadata(&roll).unwrap().len();
        handoff.stopped(run, true).unwrap();
        let mut sent = String::new();
        assert!(
            handoff
                .hand_off_from(run, from, |text| {
                    sent = text.to_owned();
                    Ok(())
                })
                .unwrap()
        );
        assert_eq!(lookup()["status"], "pending");
        let mut file = fs::OpenOptions::new().append(true).open(&roll).unwrap();
        file.write_all(user(&sent).as_bytes()).unwrap();
        assert_eq!(
            lookup()["status"],
            "pending",
            "an unanswered input is not delivered"
        );
        file.write_all(assistant.as_bytes()).unwrap();
        let accepted = lookup();
        assert_eq!(accepted["status"], "accepted");
        assert_eq!(accepted["turn"], format!("{conversation}:{from}"));
        delivery.end(name, run).unwrap();
        handoff.close(run).unwrap();
        assert_eq!(lookup(), accepted, "acceptance survives the run's fence");
        for stray in ["agy_home", "claude_projects"] {
            let mut invalid = value.clone();
            invalid[stray] = serde_json::to_value(&node.home).unwrap();
            fs::write(
                dir.join(RECIPIENT_FILE),
                serde_json::to_vec(&invalid).unwrap(),
            )
            .unwrap();
            assert!(Recipient::load(&dir).is_err(), "Codex must refuse {stray}");
        }
        fs::write(
            dir.join(RECIPIENT_FILE),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn an_unsupported_provider_is_never_provisioned_as_agy() {
        let node = node();
        let delivery = delivery(&node);
        let mut child = child(&node, "unsupported", *genid());
        child.provider = Provider::Mistral;
        let error = delivery.provision(&child).unwrap_err();
        assert!(format!("{error:#}").contains("no recipient locator"));
        assert!(!node.data.join(PROFILES).join(child.name).exists());
    }

    /// The profile is the node's: its signer, workspace, the workspace's
    /// receipt route, the run's persona, an adapter that runs the node's
    /// own zooid, and the node's pause. The node's discovery finds it, and
    /// provisioning again changes nothing.
    #[test]
    fn a_committed_child_is_provisioned_from_what_the_node_holds() {
        let node = node();
        let delivery = delivery(&node);
        let dir = delivery
            .provision(&child(&node, "fed-one", *genid()))
            .unwrap();
        assert_eq!(dir, node.data.join(PROFILES).join("fed-one"));
        let policy = profile(&node, "fed-one");
        assert_eq!(
            policy.provider,
            super::super::delivery_policy::Provider::Spawn
        );
        assert_eq!(policy.workspace, node.workspace);
        assert_eq!(policy.persona, node.persona);
        assert_eq!(policy.receipt_root, [7; 32]);
        let adapter = policy.adapter.clone().unwrap();
        let shim = fs::read_to_string(&adapter).unwrap();
        assert!(
            shim.contains(&format!("{:?}", node.zooid.to_str().unwrap())),
            "{shim}"
        );
        assert!(shim.contains("\"delivery-adapter\""), "{shim}");
        let recipient = faculties::spawn::handoff::Recipient::load(&dir).unwrap();
        assert_eq!(recipient.zooid, "fed-one");
        assert_eq!(recipient.state_dir, node.state);
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join(RECIPIENT_FILE)).unwrap()).unwrap();
        assert!(metadata.get("provider").is_none());
        assert_eq!(metadata["agy_home"], node.home.to_str().unwrap());
        let (found, problems) = Provisioned::discover(&node.data, node.signer);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(found, [policy]);
        let before = fs::read(dir.join(POLICY)).unwrap();
        delivery
            .provision(&child(&node, "fed-one", *genid()))
            .unwrap();
        assert_eq!(fs::read(dir.join(POLICY)).unwrap(), before);
        assert_eq!(
            found[0],
            profile(&node, "fed-one"),
            "the same policy digest"
        );
    }

    #[test]
    fn new_workspace_reprovisions_only_the_resumed_profile_and_never_adopts_old_authority() {
        let node = node();
        let name = "fed-resume";
        let before = delivery(&node);
        let first = *genid();
        let handoff = Handoff::new(&node.state, name);
        let dir = before.provision(&child(&node, name, first)).unwrap();
        handoff.open(first, 0).unwrap();
        let old = before.bind(name, first, "original").unwrap();
        let policy = profile(&node, name);
        assert_eq!(policy.current().unwrap().unwrap().workspace, node.workspace);
        before.end(name, first).unwrap();
        handoff.close(first).unwrap();
        let grant = dir.join(super::super::delivery_policy::GRANT);
        let saved = fs::read(&grant).unwrap();
        let mut after = delivery(&node);
        after.workspace = *genid();
        let next = *genid();
        after.provision(&child(&node, name, next)).unwrap();
        assert_eq!(fs::read(&grant).unwrap(), saved);
        assert!(profile(&node, name).current().unwrap().is_none());
        assert!(after.issued().unwrap()[name].rotation.is_none());
        handoff.open(next, 0).unwrap();
        let fresh = after.bind(name, next, "successor").unwrap();
        assert_ne!(fresh, old);
        assert_eq!(
            policy.current().unwrap_err().to_string(),
            "delivery policy changed"
        );
        let current = profile(&node, name).current().unwrap().unwrap();
        assert_eq!(
            (current.binding, current.workspace, current.run),
            (fresh, after.workspace, Some(next))
        );
        let record: serde_json::Value = serde_json::from_slice(&fs::read(grant).unwrap()).unwrap();
        assert!(record["spawn"]["predecessor"].is_null());
        after.end(name, next).unwrap();
        handoff.close(next).unwrap();
    }

    /// A run that holds custody is bound to the conversation its agy
    /// named, and telling it again binds nothing new.
    #[test]
    fn a_run_in_custody_is_bound_once() {
        let node = node();
        let delivery = delivery(&node);
        let run = *genid();
        delivery.provision(&child(&node, "fed-bound", run)).unwrap();
        Handoff::new(&node.state, "fed-bound").open(run, 0).unwrap();
        let binding = delivery.bind("fed-bound", run, "c-first").unwrap();
        let current = profile(&node, "fed-bound").current().unwrap().unwrap();
        assert_eq!(current.binding, binding);
        assert_eq!(current.run, Some(run));
        assert_eq!(current.conversation, "c-first");
        assert_eq!(delivery.bind("fed-bound", run, "c-first").unwrap(), binding);
    }

    /// A run that does not hold custody is bound to nothing: one never
    /// opened, and one fenced.
    #[test]
    fn a_run_out_of_custody_is_bound_to_nothing() {
        let node = node();
        let delivery = delivery(&node);
        let (never, fenced) = (*genid(), *genid());
        delivery
            .provision(&child(&node, "fed-out", fenced))
            .unwrap();
        assert!(delivery.bind("fed-out", never, "c-never").is_err());
        let handoff = Handoff::new(&node.state, "fed-out");
        handoff.open(fenced, 0).unwrap();
        handoff.close(fenced).unwrap();
        assert!(delivery.bind("fed-out", fenced, "c-fenced").is_err());
        assert_eq!(profile(&node, "fed-out").current().unwrap(), None);
    }

    #[test]
    fn only_a_tool_change_with_the_same_profile_and_recipient_carries_evidence() {
        for change in ["release", "recipient", "persona", "receipts"] {
            let node = node();
            let mut delivery = delivery(&node);
            let name = "fed-switch";
            let (first, next) = (*genid(), *genid());
            let handoff = Handoff::new(&node.state, name);
            delivery.provision(&child(&node, name, first)).unwrap();
            handoff.open(first, 0).unwrap();
            let binding = delivery.bind(name, first, "first").unwrap();
            let prior = profile(&node, name).adapter.unwrap();
            delivery.end(name, first).unwrap();
            handoff.close(first).unwrap();

            let tool = node.zooid.with_file_name("new-zooid");
            let home = node.home.with_file_name("other");
            let mut successor = child(&node, name, next);
            successor.zooid = &tool;
            match change {
                "recipient" => successor.transcript_root = &home,
                "persona" => successor.persona = *genid(),
                "receipts" => delivery.receipt_root = Box::new(|| Ok([8; 32])),
                _ => {}
            }
            delivery.provision(&successor).unwrap();
            let issued = delivery.issued().unwrap()[name].clone();
            assert_eq!(issued.rotation.is_some(), change == "release", "{change}");
            if let Some(old) = issued.rotation {
                assert_eq!(old.binding.id, binding);
                assert_eq!(old.binding.run, Some(first));
                assert_eq!(old.adapter, prior);
                assert_ne!(profile(&node, name).adapter.unwrap(), prior);
            }
            delivery.end(name, next).unwrap();
            assert!(!delivery.issued().unwrap().contains_key(name));

            // The owner stopped after provisioning, before publishing a grant.
            // Its replacement knows only the profile on disk.
            let retry = delivery_in(&node, Arc::default());
            successor.run = *genid();
            retry.provision(&successor).unwrap();
            let proof = retry.issued().unwrap()[name].rotation.clone();
            assert_eq!(
                proof.map(|p| p.binding.id),
                (change == "release").then_some(binding),
                "{change}"
            );
            if change == "release" {
                let dir = retry.profile(name);
                let marker = dir.join(ADAPTER_SWITCH);
                let original = fs::read(&marker).unwrap();
                write_atomic(&marker, &[0; 32]).unwrap();
                successor.run = *genid();
                retry.provision(&successor).unwrap();
                assert!(retry.issued().unwrap()[name].rotation.is_none());

                write_atomic(&marker, &original).unwrap();
                successor.run = *genid();
                retry.provision(&successor).unwrap();
                handoff.open(successor.run, 0).unwrap();
                retry.bind(name, successor.run, "second").unwrap();
                retry.end(name, successor.run).unwrap();
                handoff.close(successor.run).unwrap();
                successor.run = *genid();
                retry.provision(&successor).unwrap();
                assert!(retry.issued().unwrap()[name].rotation.is_none());
            }
        }
    }

    /// The successor's binding replaces its predecessor's and names it, so
    /// the predecessor's unresolved deliveries are looked up; the
    /// predecessor, fenced, binds nothing afterwards.
    #[test]
    fn a_successor_replaces_its_fenced_predecessor() {
        let node = node();
        let delivery = delivery(&node);
        let (first, second) = (*genid(), *genid());
        delivery
            .provision(&child(&node, "fed-next", first))
            .unwrap();
        let handoff = Handoff::new(&node.state, "fed-next");
        handoff.open(first, 0).unwrap();
        let old = delivery.bind("fed-next", first, "c-first").unwrap();
        handoff.close(first).unwrap();
        delivery
            .provision(&child(&node, "fed-next", second))
            .unwrap();
        handoff.open(second, 0).unwrap();
        let new = delivery.bind("fed-next", second, "c-second").unwrap();
        assert_ne!(new, old);
        let policy = profile(&node, "fed-next");
        let current = policy.current().unwrap().unwrap();
        assert_eq!(
            (current.run, current.conversation.as_str()),
            (Some(second), "c-second")
        );
        let (_, predecessor) = policy.adapter_authority(&current.clone().into()).unwrap();
        let predecessor = predecessor.unwrap();
        assert_eq!(
            (
                predecessor.id,
                predecessor.run,
                predecessor.conversation.as_str()
            ),
            (old, Some(first), "c-first")
        );
        assert!(delivery.bind("fed-next", first, "c-first").is_err());
        assert_eq!(
            profile(&node, "fed-next")
                .current()
                .unwrap()
                .unwrap()
                .binding,
            new
        );
    }

    /// While the node's delivery is paused nothing is bound; once it is
    /// not, the same run binds, once.
    #[test]
    fn a_bind_refused_while_paused_binds_once_resumed() {
        let node = node();
        let delivery = delivery(&node);
        let run = *genid();
        delivery
            .provision(&child(&node, "fed-paused", run))
            .unwrap();
        Handoff::new(&node.state, "fed-paused")
            .open(run, 0)
            .unwrap();
        fs::write(node.data.join(PAUSED), "").unwrap();
        assert!(delivery.bind("fed-paused", run, "c-paused").is_err());
        fs::remove_file(node.data.join(PAUSED)).unwrap();
        let binding = delivery.bind("fed-paused", run, "c-paused").unwrap();
        assert_eq!(
            delivery.bind("fed-paused", run, "c-paused").unwrap(),
            binding
        );
    }

    /// The adapter runs the zooid the node's launches run: the first on
    /// the launch PATH, resolved; an absolute one as it is; none found
    /// refuses.
    #[test]
    fn the_adapter_runs_the_zooid_the_launch_path_finds_first() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (own, installed, empty) =
            (root.join("own"), root.join("installed"), root.join("empty"));
        for dir in [&own, &installed, &empty] {
            fs::create_dir(dir).unwrap();
        }
        let generation = root.join("generation-7-zooid");
        for file in [&generation, &installed.join("zooid")] {
            fs::write(file, "#!/bin/sh\n").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink(&generation, own.join("zooid")).unwrap();
        fs::write(empty.join("zooid"), "not executable").unwrap();
        let path = format!(
            "{}:{}:{}",
            empty.display(),
            own.display(),
            installed.display()
        );
        assert_eq!(resolve_tool("zooid", &path).unwrap(), generation);
        let absolute = installed.join("zooid");
        assert_eq!(
            resolve_tool(absolute.to_str().unwrap(), "").unwrap(),
            absolute
        );
        assert!(resolve_tool("zooid", &empty.display().to_string()).is_err());
    }

    /// A bind on its own thread, paused under the run's custody and the
    /// grant's lock, before its grant's publication, until released.
    struct Paused {
        release: std::sync::mpsc::Sender<()>,
        thread: std::thread::JoinHandle<Result<Id>>,
    }

    fn paused_bind(
        delivery: &Arc<SpawnDelivery>,
        name: &'static str,
        run: Id,
        conversation: &'static str,
    ) -> Paused {
        let (inside, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let delivery = delivery.clone();
        let thread = std::thread::spawn(move || {
            delivery.bind_inner(name, run, conversation, move || {
                inside.send(()).unwrap();
                released.recv().unwrap();
            })
        });
        entered
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        Paused { release, thread }
    }

    /// `op` on its own thread, and whether it has finished.
    fn racing(
        op: impl FnOnce() + Send + 'static,
    ) -> (std::thread::JoinHandle<()>, Arc<AtomicBool>) {
        let done = Arc::new(AtomicBool::new(false));
        let finished = done.clone();
        let thread = std::thread::spawn(move || {
            op();
            finished.store(true, Ordering::SeqCst);
        });
        (thread, done)
    }

    fn some_time() {
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    fn late_offer(binding: Id, run: Id) -> Offer {
        Offer {
            delivery: *genid(),
            binding,
            run,
            conversation: "c-old".to_owned(),
            from: 0,
            report: "News: late.\n".to_owned(),
            state: OfferState::Prepared,
        }
    }

    /// The old run's callback is paused between its custody check and its
    /// grant; its parent then ends it, with no successor: the profile's
    /// retirement, then the run's fence. Both wait for the grant, so the
    /// grant is published while the run holds custody and is retired before
    /// the fence: no moment has a dead run's grant active. Retired, the
    /// profile selects nothing; an offer that reached the old run anyway is
    /// refused before anything is prepared and never presented to it; a
    /// later callback of the old run binds nothing.
    #[test]
    fn a_paused_bind_holds_off_its_runs_fence_and_a_retired_run_gets_nothing() {
        const NAME: &str = "fed-paused-end";
        let node = node();
        let delivery = Arc::new(delivery(&node));
        let run = *genid();
        delivery.provision(&child(&node, NAME, run)).unwrap();
        let handoff = Handoff::new(&node.state, NAME);
        handoff.open(run, 0).unwrap();
        let paused = paused_bind(&delivery, NAME, run, "c-old");
        let (state, ending) = (node.state.clone(), delivery.clone());
        let (fence, fenced) = racing(move || {
            ending.end(NAME, run).unwrap();
            Handoff::new(&state, NAME).close(run).unwrap();
        });
        some_time();
        assert!(
            !fenced.load(Ordering::SeqCst),
            "the end waits for the grant's publication"
        );
        assert_eq!(
            profile(&node, NAME).current().unwrap(),
            None,
            "nothing published yet"
        );
        paused.release.send(()).unwrap();
        let binding = paused.thread.join().unwrap().unwrap();
        fence.join().unwrap();
        let policy = profile(&node, NAME);
        assert_eq!(
            policy.current().unwrap(),
            None,
            "retired: nothing is selected"
        );
        let saved: serde_json::Value = serde_json::from_slice(
            &fs::read(
                node.data
                    .join(PROFILES)
                    .join(NAME)
                    .join(super::super::delivery_policy::GRANT),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved["binding"],
            format!("{binding:x}"),
            "the grant stays as evidence"
        );
        assert_eq!(saved["run"], format!("{run:x}"));
        assert_eq!(
            handoff.deliver(late_offer(binding, run)).unwrap(),
            Answer::RefusedBeforePrepare
        );
        handoff.stopped(run, true).unwrap();
        for path in [OfferPath::Stdin, OfferPath::Hook] {
            assert!(
                !handoff
                    .hand_off(run, path, |_| bail!("presented to a fenced run"))
                    .unwrap()
            );
        }
        assert!(delivery.bind(NAME, run, "c-old").is_err());
    }

    /// The old run's callback is paused between its custody check and its
    /// grant; its parent finishes it and the successor takes custody. Both
    /// wait for the old grant, so the successor's binding replaces it and
    /// names it; an offer to the old binding is refused before anything is
    /// prepared, so the predecessor lookup finds nothing of it and it is
    /// never presented; a later callback of the old run binds nothing.
    #[test]
    fn a_successor_waits_for_a_paused_bind_and_replaces_it() {
        const NAME: &str = "fed-paused-next";
        let node = node();
        let delivery = Arc::new(delivery(&node));
        let (run, successor) = (*genid(), *genid());
        delivery.provision(&child(&node, NAME, run)).unwrap();
        let handoff = Handoff::new(&node.state, NAME);
        handoff.open(run, 0).unwrap();
        let paused = paused_bind(&delivery, NAME, run, "c-old");
        let (state, ending) = (node.state.clone(), delivery.clone());
        let (replacing, replaced) = racing(move || {
            ending.end(NAME, run).unwrap();
            let handoff = Handoff::new(&state, NAME);
            handoff.close(run).unwrap();
            handoff.open(successor, 0).unwrap();
        });
        some_time();
        assert!(
            !replaced.load(Ordering::SeqCst),
            "the fence and the successor wait for the grant"
        );
        paused.release.send(()).unwrap();
        let old = paused.thread.join().unwrap().unwrap();
        replacing.join().unwrap();
        delivery.provision(&child(&node, NAME, successor)).unwrap();
        assert_eq!(
            profile(&node, NAME).current().unwrap(),
            None,
            "the dead run's grant stays paused"
        );
        let new = delivery.bind(NAME, successor, "c-new").unwrap();
        let policy = profile(&node, NAME);
        let current = policy.current().unwrap().unwrap();
        assert_eq!((current.binding, current.run), (new, Some(successor)));
        let (_, predecessor) = policy.adapter_authority(&current.into()).unwrap();
        let predecessor = predecessor.unwrap();
        assert_eq!((predecessor.id, predecessor.run), (old, Some(run)));
        let offer = late_offer(old, run);
        assert_eq!(
            handoff.deliver(offer.clone()).unwrap(),
            Answer::RefusedBeforePrepare
        );
        handoff.stopped(run, true).unwrap();
        assert!(
            !handoff
                .hand_off(run, OfferPath::Stdin, |_| bail!(
                    "presented to a fenced run"
                ))
                .unwrap()
        );
        assert_eq!(
            handoff
                .lookup(old, offer.delivery, true, |_| bail!("never prepared"))
                .unwrap(),
            Answer::Held
        );
        assert!(delivery.bind(NAME, run, "c-old").is_err());
        assert_eq!(
            profile(&node, NAME).current().unwrap().unwrap().binding,
            new
        );
    }

    /// A run's bind compares against the binding current when the run was
    /// committed: a grant issued meanwhile by anyone else is never adopted,
    /// however often the callback is retried, and the run stays unbound.
    #[test]
    fn a_bind_never_adopts_a_grant_issued_after_its_run_was_committed() {
        const NAME: &str = "fed-cas";
        let node = node();
        let delivery = delivery(&node);
        let handoff = Handoff::new(&node.state, NAME);
        let (first, second) = (*genid(), *genid());
        delivery.provision(&child(&node, NAME, first)).unwrap();
        handoff.open(first, 0).unwrap();
        let old = delivery.bind(NAME, first, "c-first").unwrap();
        handoff.close(first).unwrap();
        delivery.provision(&child(&node, NAME, second)).unwrap();
        handoff.open(second, 0).unwrap();
        // The trusted launch hook issues another grant meanwhile.
        let args: Vec<std::ffi::OsString> = vec![
            "--data-dir".into(),
            node.data.clone().into_os_string(),
            "--profile".into(),
            NAME.into(),
            "--conversation".into(),
            "c-other".into(),
            "--run".into(),
            format!("{:x}", *genid()).into(),
            "--replaces".into(),
            format!("{old:x}").into(),
        ];
        super::super::delivery_policy::bind_command(&args).unwrap();
        let other = profile(&node, NAME).current().unwrap().unwrap();
        assert_eq!(other.conversation, "c-other");
        for _ in 0..2 {
            assert!(delivery.bind(NAME, second, "c-second").is_err());
        }
        assert_eq!(profile(&node, NAME).current().unwrap().unwrap(), other);
        // A run the node never committed binds nothing either.
        assert!(delivery.bind(NAME, *genid(), "c-stray").is_err());
    }

    /// A run that ended binds nothing, though its fence has not come yet:
    /// its end retired the profile and forgot the run.
    #[test]
    fn an_ended_run_binds_nothing_before_its_fence() {
        const NAME: &str = "fed-ended";
        let node = node();
        let delivery = delivery(&node);
        let run = *genid();
        let dir = delivery.provision(&child(&node, NAME, run)).unwrap();
        Handoff::new(&node.state, NAME).open(run, 0).unwrap();
        delivery.end(NAME, run).unwrap();
        assert!(delivery.bind(NAME, run, "c-late").is_err());
        assert_eq!(profile(&node, NAME).current().unwrap(), None);
        assert!(!dir.join(super::super::delivery_policy::GRANT).exists());
        assert!(dir.join(RETIRED).is_file());
    }

    /// Provisioning a successor does not reactivate its dead predecessor's
    /// grant: nothing is selected until the successor itself binds.
    #[test]
    fn a_successor_dispatches_nothing_until_it_binds() {
        const NAME: &str = "fed-gap";
        let node = node();
        let delivery = delivery(&node);
        let (first, second) = (*genid(), *genid());
        delivery.provision(&child(&node, NAME, first)).unwrap();
        let handoff = Handoff::new(&node.state, NAME);
        handoff.open(first, 0).unwrap();
        let old = delivery.bind(NAME, first, "c-first").unwrap();
        delivery.end(NAME, first).unwrap();
        handoff.close(first).unwrap();
        delivery.provision(&child(&node, NAME, second)).unwrap();
        assert_eq!(
            profile(&node, NAME).current().unwrap(),
            None,
            "the dead run's grant stays paused"
        );
        handoff.open(second, 0).unwrap();
        assert_eq!(
            profile(&node, NAME).current().unwrap(),
            None,
            "custody alone selects nothing"
        );
        let new = delivery.bind(NAME, second, "c-second").unwrap();
        let policy = profile(&node, NAME);
        let current = policy.current().unwrap().unwrap();
        assert_eq!((current.binding, current.run), (new, Some(second)));
        let (_, predecessor) = policy.adapter_authority(&current.into()).unwrap();
        assert_eq!(predecessor.map(|p| p.id), Some(old));
    }

    /// An end told late, for a run whose successor is already committed,
    /// retires nothing: the successor binds and stays selected.
    #[test]
    fn a_late_end_never_retires_a_successor() {
        const NAME: &str = "fed-late-end";
        let node = node();
        let delivery = delivery(&node);
        let (first, second) = (*genid(), *genid());
        delivery.provision(&child(&node, NAME, first)).unwrap();
        let handoff = Handoff::new(&node.state, NAME);
        handoff.open(first, 0).unwrap();
        delivery.bind(NAME, first, "c-first").unwrap();
        delivery.end(NAME, first).unwrap();
        handoff.close(first).unwrap();
        delivery.provision(&child(&node, NAME, second)).unwrap();
        handoff.open(second, 0).unwrap();
        delivery.end(NAME, first).unwrap();
        let new = delivery.bind(NAME, second, "c-second").unwrap();
        delivery.end(NAME, first).unwrap();
        let current = profile(&node, NAME).current().unwrap().unwrap();
        assert_eq!((current.binding, current.run), (new, Some(second)));
    }

    /// A zooid that ended with no successor dispatches nothing more, but
    /// its grant stays as evidence; its next context, provisioned again,
    /// binds as its successor.
    #[test]
    fn retirement_stops_dispatch_and_keeps_the_grant_for_the_next_context() {
        let node = node();
        let delivery = delivery(&node);
        let (first, later) = (*genid(), *genid());
        let dir = delivery
            .provision(&child(&node, "fed-rest", first))
            .unwrap();
        let handoff = Handoff::new(&node.state, "fed-rest");
        handoff.open(first, 0).unwrap();
        let old = delivery.bind("fed-rest", first, "c-first").unwrap();
        delivery.end("fed-rest", first).unwrap();
        handoff.close(first).unwrap();
        assert_eq!(profile(&node, "fed-rest").current().unwrap(), None);
        assert!(dir.join(super::super::delivery_policy::GRANT).is_file());
        delivery.end("fed-rest", first).unwrap();
        delivery
            .provision(&child(&node, "fed-rest", later))
            .unwrap();
        handoff.open(later, 0).unwrap();
        let new = delivery.bind("fed-rest", later, "c-later").unwrap();
        let policy = profile(&node, "fed-rest");
        let current = policy.current().unwrap().unwrap();
        let (_, predecessor) = policy.adapter_authority(&current.into()).unwrap();
        assert_eq!(predecessor.map(|p| p.id), Some(old));
        assert_ne!(new, old);
        delivery.end("never-provisioned", *genid()).unwrap();
    }

    /// The feeder fences its own run (its context ended, it despawned or
    /// it was stopped) before the node drains it and tells its end. In
    /// that interval the grant is still active on disk, but the node
    /// selects nothing for a run out of custody, so no new offer is
    /// dispatched to it.
    #[test]
    fn a_run_its_feeder_fenced_selects_nothing_before_its_end() {
        const NAME: &str = "fed-own-fence";
        let node = node();
        let delivery = delivery(&node);
        let run = *genid();
        delivery.provision(&child(&node, NAME, run)).unwrap();
        let handoff = Handoff::new(&node.state, NAME);
        handoff.open(run, 0).unwrap();
        let binding = delivery.bind(NAME, run, "c-fenced").unwrap();
        assert_eq!(
            selected(&node.runs, &node, NAME),
            Some((binding, Some(run)))
        );
        handoff.close(run).unwrap();
        assert!(
            profile(&node, NAME).current().unwrap().is_some(),
            "before its end the grant is still active on disk"
        );
        assert_eq!(
            selected(&node.runs, &node, NAME),
            None,
            "a run out of custody is selected for nothing"
        );
        delivery.end(NAME, run).unwrap();
        assert_eq!(selected(&node.runs, &node, NAME), None);
    }

    /// The check is made before the adapter takes the sidecar's lock, so
    /// the run can be fenced between them. A Deliver for a run in the
    /// sidecar's fence history is refused before anything is prepared and
    /// writes nothing. Once [`FENCED_KEPT`] later fences have pushed the run
    /// out of that history, a Deliver is prepared again but never handed
    /// off, and the successor's predecessor lookup withdraws it: there the
    /// app prevents its handoff, not its preparation.
    #[test]
    fn a_fence_after_the_check_is_refused_and_past_its_history_prevents_handoff() {
        use faculties::spawn::handoff::FENCED_KEPT;
        const NAME: &str = "fed-check-gap";
        let node = node();
        let delivery = delivery(&node);
        let (run, next) = (*genid(), *genid());
        delivery.provision(&child(&node, NAME, run)).unwrap();
        let handoff = Handoff::new(&node.state, NAME);
        handoff.open(run, 0).unwrap();
        let binding = delivery.bind(NAME, run, "c-gap").unwrap();
        assert!(
            selected(&node.runs, &node, NAME).is_some(),
            "the check passes"
        );
        handoff.close(run).unwrap();
        let sidecar = node.state.join(format!("{NAME}.offer.json"));
        let before = fs::read(&sidecar).unwrap();
        let refused = late_offer(binding, run);
        assert_eq!(
            handoff.deliver(refused.clone()).unwrap(),
            Answer::RefusedBeforePrepare,
            "a fenced run's Deliver is refused"
        );
        assert_eq!(fs::read(&sidecar).unwrap(), before, "and writes nothing");
        assert_eq!(
            selected(&node.runs, &node, NAME),
            None,
            "the next check fails"
        );
        for _ in 0..FENCED_KEPT {
            let other = *genid();
            handoff.open(other, 0).unwrap();
            handoff.close(other).unwrap();
        }
        let offer = late_offer(binding, run);
        assert_eq!(
            handoff.deliver(offer.clone()).unwrap(),
            Answer::Pending,
            "prepared once the fence history no longer holds the run"
        );
        handoff.stopped(run, true).unwrap();
        for path in [OfferPath::Stdin, OfferPath::Hook] {
            assert!(
                !handoff.hand_off(run, path, |_| Ok(())).unwrap(),
                "never handed off by {path:?}"
            );
        }
        assert_eq!(
            handoff
                .lookup(binding, offer.delivery, false, |_| Ok(String::new()))
                .unwrap(),
            Answer::Pending,
            "held for the successor"
        );
        delivery.end(NAME, run).unwrap();
        delivery.provision(&child(&node, NAME, next)).unwrap();
        handoff.open(next, 0).unwrap();
        delivery.bind(NAME, next, "c-gap-next").unwrap();
        assert_eq!(
            handoff
                .lookup(binding, offer.delivery, true, |_| Ok(String::new()))
                .unwrap(),
            Answer::NotSubmitted,
            "the successor's predecessor lookup withdraws it"
        );
        assert_eq!(
            handoff
                .lookup(binding, refused.delivery, true, |_| Ok(String::new()))
                .unwrap(),
            Answer::Held,
            "the refused one was never there: only its owner's refusal withdraws it"
        );
    }

    /// The node process was lost while its run held custody and its grant
    /// was active: the sidecar still names the run live. A new process
    /// selects nothing for that grant before it recovered its runs (with
    /// no node-owned delivery at all, or with one that has not recovered
    /// yet), nor after recovery, nor for the next run until that run binds.
    #[test]
    fn a_grant_a_previous_process_left_selects_nothing_until_the_next_run_binds() {
        const NAME: &str = "fed-restart";
        let node = node();
        let (first, next) = (*genid(), *genid());
        let lost = delivery(&node);
        lost.provision(&child(&node, NAME, first)).unwrap();
        let handoff = Handoff::new(&node.state, NAME);
        handoff.open(first, 0).unwrap();
        let old = lost.bind(NAME, first, "c-before").unwrap();
        assert_eq!(selected(&node.runs, &node, NAME), Some((old, Some(first))));
        drop(lost);
        assert_eq!(handoff.custody().unwrap(), Some(first), "never fenced");
        let runs = Arc::new(ParentedRuns::default());
        assert_eq!(selected(&runs, &node, NAME), None, "no node-owned delivery");
        let delivery = delivery_in(&node, runs.clone());
        assert_eq!(selected(&runs, &node, NAME), None, "recovery delayed");
        delivery.end(NAME, first).unwrap();
        handoff.close(first).unwrap();
        assert_eq!(selected(&runs, &node, NAME), None, "recovered");
        delivery.provision(&child(&node, NAME, next)).unwrap();
        assert_eq!(selected(&runs, &node, NAME), None, "committed, not bound");
        handoff.open(next, 0).unwrap();
        let new = delivery.bind(NAME, next, "c-after").unwrap();
        assert_eq!(selected(&runs, &node, NAME), Some((new, Some(next))));
        let policy = profile(&node, NAME);
        let current = runs.selects(&policy).unwrap().unwrap();
        let (_, predecessor) = policy.adapter_authority(&current.into()).unwrap();
        assert_eq!(predecessor.map(|p| p.id), Some(old));
    }

    /// Across that restart, each delivery the lost run was offered is
    /// resolved by the successor's predecessor lookup as its evidence
    /// says: accepted where agy recorded its presentation, withdrawn where
    /// it was only prepared, held where it was handed off with no record.
    /// Nothing is stranded selectable and nothing is offered again.
    #[test]
    fn the_successor_resolves_a_lost_runs_offers_by_their_evidence() {
        use faculties::spawn::handoff::{INPUT_HEAD, presented_text};
        let node = node();
        let lost = delivery(&node);
        let cases = [
            ("fed-was-accepted", OfferPath::Stdin, true),
            ("fed-was-prepared", OfferPath::Stdin, false),
            ("fed-was-handed", OfferPath::Hook, false),
        ];
        let mut offers = Vec::new();
        for (name, path, idle) in cases {
            let run = *genid();
            lost.provision(&child(&node, name, run)).unwrap();
            let handoff = Handoff::new(&node.state, name);
            handoff.open(run, 0).unwrap();
            let binding = lost.bind(name, run, "c-lost").unwrap();
            let offer = late_offer(binding, run);
            assert_eq!(handoff.deliver(offer.clone()).unwrap(), Answer::Pending);
            if idle {
                handoff.stopped(run, true).unwrap();
                assert!(handoff.hand_off(run, path, |_| Ok(())).unwrap());
            } else if path == OfferPath::Hook {
                assert!(handoff.hand_off(run, path, |_| Ok(())).unwrap());
            }
            offers.push((name, run, offer));
        }
        drop(lost);
        let runs = Arc::new(ParentedRuns::default());
        let delivery = delivery_in(&node, runs.clone());
        for (name, run, _) in &offers {
            assert_eq!(selected(&runs, &node, name), None, "{name} before recovery");
            delivery.end(name, *run).unwrap();
            Handoff::new(&node.state, name).close(*run).unwrap();
        }
        let presented = |offer: &Offer| {
            let text = presented_text(offer.delivery, &offer.report);
            format!(
                "{}\n{}\n",
                serde_json::json!({"step_index": 4, "source": "USER_EXPLICIT",
                    "type": "USER_INPUT", "status": "DONE",
                    "content": format!("{INPUT_HEAD}{}\n\n</USER_REQUEST>",
                        text.trim_end_matches('\n'))}),
                serde_json::json!({"step_index": 5, "source": "MODEL",
                    "type": "PLANNER_RESPONSE", "status": "DONE", "input_tokens": 100}),
            )
        };
        let mut answers = Vec::new();
        for (name, _, offer) in &offers {
            let next = *genid();
            delivery.provision(&child(&node, name, next)).unwrap();
            let handoff = Handoff::new(&node.state, name);
            handoff.open(next, 0).unwrap();
            delivery.bind(name, next, "c-next").unwrap();
            let policy = profile(&node, name);
            let current = runs
                .selects(&policy)
                .unwrap()
                .expect("the successor is selected");
            let (_, predecessor) = policy.adapter_authority(&current.into()).unwrap();
            assert_eq!(predecessor.map(|p| p.id), Some(offer.binding));
            let accepted = *name == "fed-was-accepted";
            answers.push(
                handoff
                    .lookup(offer.binding, offer.delivery, true, |offer| {
                        Ok(if accepted {
                            presented(offer)
                        } else {
                            String::new()
                        })
                    })
                    .unwrap()
                    .status(),
            );
        }
        assert_eq!(answers, ["accepted", "not_submitted", "held"]);
    }

    /// Profiles the node does not parent select as before, in a process
    /// that committed nothing: a Codex window's and a spawn-agy profile a
    /// launch script bound.
    #[test]
    fn profiles_the_node_does_not_parent_select_as_before() {
        use std::ffi::OsString;
        let node = node();
        let runs = ParentedRuns::default();
        let owner = node.data.join("orient");
        ensure_private_dir(&owner).unwrap();
        let adapter = node.data.join("adapter.py");
        fs::write(&adapter, "# adapter\n").unwrap();
        let mut found = Vec::new();
        for (name, provider, run) in [
            ("codex-window", "codex-app-server", None),
            ("script-agy", "spawn-agy", Some(*genid())),
        ] {
            let dir = node.data.join(PROFILES).join(name);
            ensure_private_dir(&node.data.join(PROFILES)).unwrap();
            ensure_private_dir(&dir).unwrap();
            let policy = serde_json::json!({
                "provider": provider,
                "expected_signer": hex::encode(node.signer),
                "workspace": format!("{:x}", node.workspace),
                "persona": format!("{:x}", *genid()),
                "receipt_root": hex::encode([7u8; 32]),
                "owner_dir": owner,
                "pause_files": [],
                "adapter": adapter,
            });
            write_atomic(&dir.join(POLICY), &serde_json::to_vec(&policy).unwrap()).unwrap();
            let mut args: Vec<OsString> = vec![
                "--data-dir".into(),
                node.data.clone().into(),
                "--profile".into(),
                name.into(),
                "--conversation".into(),
                "c-own".into(),
            ];
            if let Some(run) = run {
                args.extend(["--run".into(), format!("{run:x}").into()]);
            }
            super::super::delivery_policy::bind_command(&args).unwrap();
            found.push(selected(&runs, &node, name).map(|(_, run)| run));
        }
        assert!(found[0].is_some_and(|run| run.is_none()), "{found:?}");
        assert!(found[1].is_some_and(|run| run.is_some()), "{found:?}");
    }

    /// The first dispatch of a fresh offer is refused before preparing
    /// because its run was fenced during the adapter call. The node
    /// withdraws that offer under its own binding, the run's binding ends
    /// cleanly (its owner stopped on the acceptance it dropped, nothing
    /// else), and the successor's binding is offered the same news under a
    /// new delivery ID, presented once and settled as usual.
    #[test]
    fn a_refused_first_dispatch_is_withdrawn_and_its_news_reaches_the_successor_once() {
        exercise_successor(FirstOutcome::Refused);
    }

    #[test]
    fn only_the_original_adapter_can_withdraw_a_held_offer_after_a_release_switch() {
        exercise_successor(FirstOutcome::Rotate);
    }

    #[test]
    fn a_fenced_hand_off_acknowledged_outside_the_provider_allows_the_next_message() {
        exercise_successor(FirstOutcome::Read);
    }

    #[test]
    fn read_after_an_intervening_binding() {
        exercise_successor(FirstOutcome::ReadAfterBind);
    }

    enum FirstOutcome {
        Refused,
        Rotate,
        Read,
        ReadAfterBind,
    }

    fn exercise_successor(outcome: FirstOutcome) {
        let rotate = matches!(outcome, FirstOutcome::Rotate);
        let third = matches!(outcome, FirstOutcome::ReadAfterBind);
        let read = third || matches!(outcome, FirstOutcome::Read);
        use super::super::{
            codex_delivery,
            delivery_authority::{NodeDeliveryAuthority, Source},
        };
        use crate::{config::NodeBinding, init, node_store::NodeStore, paths::Layout};
        use faculties::{
            mcp::delivery::Binding,
            orient::{
                delivery::OwnerCancel,
                ledger::{DeliveryLedger, DeliveryState},
            },
            schemas,
        };
        use std::{
            sync::Mutex,
            time::{Duration, Instant},
        };
        use triblespace::{
            core::{
                collection::{CollectionSnapshotExt, CollectionStoreExt},
                repo::SnapshotSource,
            },
            prelude::*,
        };
        const NAME: &str = "fed-refused";
        const BODY: &str = "synthetic news for a refused first dispatch";
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let layout = Layout::new(root.join("node"));
        fs::create_dir(&layout.dir).unwrap();
        let signer = init::prepare(&layout.bootstrap()).unwrap();
        let mut store = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
        let policy = faculties::collection_names::private_policy(signer.verifying_key());
        let mut workspace = crate::workspace::Workspace::new("scratch refused");
        for (role, label) in faculties::collection_names::table() {
            let source = store
                .pile
                .collection(&format!("scratch {label}"), policy.clone())
                .unwrap();
            workspace.routes.insert(role, source.handle());
        }
        let (persona, sender) = (*genid(), *genid());
        let people =
            triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(
                &store.pile.snapshot().unwrap(),
                workspace.routes[&schemas::relations::DEFAULT_SCOPE_ID],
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
            store.pile.commit(people, &signer, facts).unwrap();
        }
        let messages =
            triblespace::core::collection::Collection::<blobencodings::SimpleArchive>::open(
                &store.pile.snapshot().unwrap(),
                workspace.routes[&schemas::message::DEFAULT_SCOPE_ID],
            )
            .unwrap();
        let (facts, event) = faculties::message::message_fragment(
            sender,
            &faculties::message::Recipient::Person(persona),
            BODY,
            faculties::clock::point_now().unwrap(),
        );
        store.pile.commit(messages, &signer, facts).unwrap();
        let upkeep = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        upkeep
            .block_on(faculties::storage::ensure_downstream(
                &mut store.pile,
                people,
                &signer,
            ))
            .unwrap();
        upkeep
            .block_on(faculties::storage::ensure_downstream(
                &mut store.pile,
                messages,
                &signer,
            ))
            .unwrap();
        let view = store.config().unwrap();
        workspace.id = store.put_workspace(&view, &workspace).unwrap();
        let receipts = workspace.routes[&faculties::schemas::orient::RECEIPTS_SCOPE_ID].raw;
        let shared = Arc::new(Mutex::new(Some(store)));
        let binding = NodeBinding {
            pile: layout.default_pile(),
            key: layout.bootstrap().key,
            signer: signer.verifying_key().to_bytes(),
        };

        // The node's zooid, scripted: its first Deliver waits inside the
        // call until the test has fenced the run, then refuses before
        // preparing; later Delivers are accepted. Every call is recorded.
        let (state, tools, control) =
            (root.join("state"), root.join("tools"), root.join("adapter"));
        for dir in [&state, &tools, &control] {
            ensure_private_dir(dir).unwrap();
        }
        let zooid = tools.join("zooid");
        fs::write(
            &zooid,
            format!(
                r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time
control = pathlib.Path({control:?})
action, request = sys.argv[2], json.load(sys.stdin)
calls = control / "calls"
before = calls.read_text().splitlines() if calls.exists() else []
with calls.open("a") as log:
    log.write(json.dumps(dict(executable=sys.argv[0], action=action, delivery=request["delivery"],
        binding=request["binding"], report=request.get("report"),
        predecessor=request.get("predecessor"))) + "\n")
answer = dict(delivery=request["delivery"], binding=request["binding"])
delivers = [c for c in map(json.loads, before) if c["action"] == "deliver"]
if action == "deliver" and not delivers:
    (control / "in-call").write_text(request["delivery"])
    end = time.time() + 20
    while not (control / "fenced").exists():
        if time.time() > end:
            sys.exit(3)
        time.sleep(0.02)
    answer.update(status="held" if (control / "rotate").exists() or (control / "read").exists() else "refused_before_prepare", turn=None)
elif action == "lookup" and request.get("predecessor"):
    answer.update(status="held" if (control / "read").exists() else "not_submitted", turn=None)
elif action == "deliver":
    answer.update(status="accepted", turn="c-next:1")
else:
    accepted = [c["delivery"] for c in delivers[1:]]
    if request["delivery"] in accepted:
        answer.update(status="accepted", turn="c-next:1")
    else:
        answer.update(status="held", turn=None)
print(json.dumps(answer))
"#
            ),
        )
        .unwrap();
        fs::set_permissions(&zooid, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let runs = Arc::new(ParentedRuns::default());
        let delivery = SpawnDelivery::new(
            &layout.dir,
            &binding.pile,
            binding.signer,
            workspace.id,
            &state,
            Box::new(move || Ok(receipts)),
            runs.clone(),
        )
        .unwrap();
        let authority = NodeDeliveryAuthority::new(
            Source::Provisioned(Mutex::new(Vec::new())),
            binding.clone(),
            shared.clone(),
            runs.clone(),
        )
        .unwrap();
        let home = root.join("home").join("agy");
        let child = |run| Child {
            zooid: &zooid,
            zooid_args: &[],
            name: NAME,
            run,
            persona,
            provider: Provider::Agy,
            addressed_only: false,
            transcript_root: &home,
        };
        let load = || {
            Provisioned::load(&layout.dir.join(PROFILES).join(NAME), Some(binding.signer))
                .unwrap()
                .unwrap()
        };
        let calls = || -> Vec<serde_json::Value> {
            fs::read_to_string(control.join("calls"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(30);
            while !done() {
                assert!(Instant::now() < end, "waited 30 s for {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        if rotate {
            fs::write(control.join("rotate"), []).unwrap();
        }
        if read {
            fs::write(control.join("read"), []).unwrap();
        }
        // The run binds, and its binding's owner offers the news.
        let handoff = Handoff::new(&state, NAME);
        let (run, next) = (*genid(), *genid());
        delivery.provision(&child(run)).unwrap();
        handoff.open(run, 0).unwrap();
        let old = delivery.bind(NAME, run, "c-old").unwrap();
        let policy = Arc::new(load());
        authority.refresh_profiles(vec![policy.clone()]);
        let first = Binding::from(policy.current().unwrap().unwrap());
        assert_eq!(first.id, old);
        let ended = std::thread::scope(|scope| {
            let owner = scope.spawn(|| {
                codex_delivery::run_binding(&authority, &policy, &first, OwnerCancel::new(), |_| {})
            });
            // Its feeder fences the run while the adapter call is under way;
            // the parent ends it later, as finish_ready does.
            wait("the first Deliver", &|| control.join("in-call").exists());
            if read {
                let call = &calls()[0];
                handoff
                    .deliver(Offer {
                        delivery: Id::from_hex(call["delivery"].as_str().unwrap()).unwrap(),
                        binding: old,
                        run,
                        conversation: "c-old".into(),
                        from: 0,
                        report: call["report"].as_str().unwrap().into(),
                        state: OfferState::Prepared,
                    })
                    .unwrap();
                assert!(handoff.injection(run).unwrap().is_some());
            }
            handoff.close(run).unwrap();
            fs::write(control.join("fenced"), []).unwrap();
            owner.join().unwrap()
        });
        if rotate || read {
            assert!(ended.is_err(), "the original claim is held");
        } else {
            ended.expect("the owner stopped only on the acceptance it dropped");
        }
        delivery.end(NAME, run).unwrap();
        let refused = Id::from_hex(&fs::read_to_string(control.join("in-call")).unwrap()).unwrap();
        let ledger =
            DeliveryLedger::open(&policy.owner_dir, &layout.default_pile(), persona).unwrap();
        let next_tool = tools.join("next-zooid");
        let mut successor = child(next);
        if rotate {
            assert_eq!(ledger.unresolved().unwrap().len(), 1);
            fs::copy(&zooid, &next_tool).unwrap();
            successor.zooid = &next_tool;
        } else if read {
            assert_eq!(ledger.unresolved().unwrap().len(), 1);
        } else {
            assert!(ledger.unresolved().unwrap().is_empty());
        }

        if rotate {
            // A failed launch wrote the new policy but never bound. The
            // next attempt must still use the original adapter for lookup.
            let abandoned = *genid();
            successor.run = abandoned;
            delivery.provision(&successor).unwrap();
            delivery.end(NAME, abandoned).unwrap();
            successor.run = next;
        }
        if third {
            let middle = *genid();
            delivery.provision(&child(middle)).unwrap();
            handoff.open(middle, 0).unwrap();
            let between = delivery.bind(NAME, middle, "c-middle").unwrap();
            assert_ne!(between, old);
            handoff.close(middle).unwrap();
            delivery.end(NAME, middle).unwrap();
        }
        // The successor binds; its owner is offered the same news anew.
        delivery.provision(&successor).unwrap();
        handoff.open(next, 0).unwrap();
        let new = delivery.bind(NAME, next, "c-next").unwrap();
        let policy = Arc::new(load());
        authority.refresh_profiles(vec![policy.clone()]);
        let second = Binding::from(policy.current().unwrap().unwrap());
        assert_eq!(second.id, new);
        if rotate {
            // A changed original shim cannot settle the old offer. No
            // substitute adapter gets to try it, and there is no redelivery.
            let previous = authority.rotation(&policy, &second).unwrap().unwrap();
            let original = fs::read(&previous.adapter).unwrap();
            fs::write(&previous.adapter, b"# changed").unwrap();
            let error = codex_delivery::run_binding(
                &authority,
                &policy,
                &second,
                OwnerCancel::new(),
                |_| {},
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains("predecessor adapter changed"));
            assert_eq!(calls().len(), 1);
            assert_eq!(ledger.unresolved().unwrap().len(), 1);
            fs::write(&previous.adapter, original).unwrap();
        }
        let cancel = OwnerCancel::new();
        let settled = |ledger: &DeliveryLedger| {
            ledger
                .entries()
                .unwrap()
                .into_iter()
                .filter(|entry| entry.state == DeliveryState::Settled)
                .collect::<Vec<_>>()
        };
        let (waiting, held) = std::sync::mpsc::channel();
        let ended = std::thread::scope(|scope| {
            struct StopOnFailure<'a>(&'a OwnerCancel);
            impl Drop for StopOnFailure<'_> {
                fn drop(&mut self) {
                    self.0.cancel();
                }
            }
            let _stop = StopOnFailure(&cancel);
            let owner = scope.spawn(|| {
                codex_delivery::run_binding(&authority, &policy, &second, cancel.clone(), |id| {
                    waiting.send(id).unwrap();
                })
            });
            if read {
                // A late read must unblock this very worker without a rebind.
                assert_eq!(
                    held.recv_timeout(Duration::from_secs(30)).unwrap(),
                    Some(refused)
                );
                assert_eq!(ledger.unresolved().unwrap().len(), 1);
                let mut guard = shared.lock().unwrap();
                let store = guard.as_mut().unwrap();
                let (mut facts, _) = faculties::message::read_fragment(event, persona, None);
                let (followup, _) = faculties::message::message_fragment(
                    sender,
                    &faculties::message::Recipient::Person(persona),
                    "next unrelated message",
                    faculties::clock::point_now().unwrap(),
                );
                facts += followup;
                store.pile.commit(messages, &signer, facts).unwrap();
                upkeep
                    .block_on(faculties::storage::ensure_downstream(
                        &mut store.pile,
                        messages,
                        &signer,
                    ))
                    .unwrap();
            }
            wait("the successor's settlement", &|| {
                !settled(&ledger).is_empty()
            });
            // Long enough for the owner to offer it again, were it unsettled.
            std::thread::sleep(Duration::from_secs(2));
            cancel.cancel();
            owner.join().unwrap()
        });
        ended.expect("the successor's owner stops cleanly");

        let withdrawn = ledger.get(refused).unwrap().unwrap();
        if read {
            assert_eq!(withdrawn.state, DeliveryState::Handled);
            assert!(withdrawn.withdrawal.is_none());
            assert_eq!(withdrawn.binding, first);
            assert_eq!(handoff.offer().unwrap().unwrap().state, OfferState::Handled);
            let settled = settled(&ledger);
            assert_eq!(settled.len(), 1);
            assert_eq!(settled[0].binding, second);
            assert!(settled[0].report.contains("next unrelated message"));
            assert!(!settled[0].claim.events.contains(&event));
            assert_eq!(
                calls().iter().filter(|c| c["action"] == "deliver").count(),
                2
            );
            assert!(ledger.unresolved().unwrap().is_empty());
            authority.close().unwrap();
            drop(authority);
            shared.lock().unwrap().take().unwrap().close().unwrap();
            return;
        }
        assert_eq!(withdrawn.state, DeliveryState::Withdrawn);
        assert_eq!(withdrawn.binding, first, "under its own binding");
        let reason = withdrawn.withdrawal.as_deref().unwrap();
        let calls = calls();
        if rotate {
            let previous = authority.rotation(&policy, &second).unwrap().unwrap();
            assert!(reason.contains(&previous.digest), "{reason}");
            let lookups: Vec<_> = calls.iter().filter(|c| c["action"] == "lookup").collect();
            assert_eq!(lookups.len(), 1);
            assert_eq!(lookups[0]["executable"], zooid.to_str().unwrap());
            assert_eq!(lookups[0]["predecessor"], true);
            assert_eq!(lookups[0]["binding"], format!("{old:x}"));
            assert_eq!(lookups[0]["delivery"], format!("{refused:x}"));
        } else {
            assert!(reason.contains("refused_before_prepare"), "{reason}");
        }
        let delivers: Vec<_> = calls.iter().filter(|c| c["action"] == "deliver").collect();
        assert_eq!(delivers.len(), 2, "one Deliver per offer: {calls:#?}");
        assert_eq!(delivers[0]["delivery"], format!("{refused:x}"));
        assert_eq!(delivers[0]["binding"], format!("{old:x}"));
        assert_eq!(delivers[1]["binding"], format!("{new:x}"));
        assert_eq!(delivers[1]["executable"], successor.zooid.to_str().unwrap());
        assert_ne!(
            delivers[1]["delivery"], delivers[0]["delivery"],
            "a new delivery ID"
        );
        for deliver in &delivers {
            assert!(
                deliver["report"].as_str().is_some_and(|r| r.contains(BODY)),
                "{deliver}"
            );
        }
        let settled = settled(&ledger);
        assert_eq!(settled.len(), 1, "presented exactly once");
        assert_eq!(
            format!("{:x}", settled[0].delivery),
            delivers[1]["delivery"]
        );
        assert_eq!(settled[0].binding, second);
        assert_eq!(
            settled[0].claim.events, withdrawn.claim.events,
            "the same news"
        );
        assert!(settled[0].claim.events.contains(&event));
        assert_eq!(ledger.entries().unwrap().len(), 2);
        assert!(ledger.unresolved().unwrap().is_empty());
        authority.close().unwrap();
        drop(authority);
        let store = shared.lock().unwrap().take().unwrap();
        store.close().unwrap();
    }
    #[test]
    fn embedded_zooid_args_adapter_shim_execs_erlkonig_zooid_delivery_adapter() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let data = temp.path().join("data");
        let pile = temp.path().join("self.pile");
        let state = temp.path().join("state");
        std::fs::create_dir_all(&data)?;
        let delivery = SpawnDelivery::new(&data, &pile, [7u8; 32], *genid(), &state, Box::new(|| Ok([1u8; 32])), Arc::new(ParentedRuns::default()))?;
        let shim_path = delivery.adapter(
            Path::new("/Applications/Erlkonig.app/Contents/MacOS/erlkonig"),
            &["zooid".into()],
        )?;
        let shim = std::fs::read_to_string(&shim_path)?;
        assert!(
            shim.contains("ZOOID = \"/Applications/Erlkonig.app/Contents/MacOS/erlkonig\""),
            "{shim}"
        );
        assert!(shim.contains("ZOOID_ARGS = [\"zooid\"]"), "{shim}");
        assert!(shim.contains("*ZOOID_ARGS, \"delivery-adapter\""), "{shim}");
        Ok(())
    }

    /// Explicit original-binding reconciliation for an old fenced Prepared +
    /// Offered pair across a workspace rotation (where native automatic
    /// recovery rightly refuses). Verifies:
    /// 1. Native authority refusal is preserved before reconciliation.
    /// 2. Live custody, wrong tuple fields, and Handing offers are refused.
    /// 3. Crash interruption leaving (Withdrawn, Offered) retries cleanly to
    ///    (Withdrawn, Withdrawn) via `reconcile_prepared_command`.
    /// 4. Cold reopen confirms zero unresolved ledger entries, Withdrawn
    ///    sidecar, and fresh delivery on the rotated workspace succeeds.
    #[test]
    fn explicit_original_binding_reconciliation_unblocks_fenced_prepared_pair_across_rotation()
    -> Result<()> {
        use super::super::delivery_policy::reconcile_prepared_command;
        use faculties::orient::{
            PresentationClaim,
            delivery::OwnerLock,
            ledger::{Binding, DeliveryEntry, DeliveryLedger, DeliveryState},
        };
        use faculties::spawn::handoff::{Answer, Offer, OfferState};

        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let data = root.join("node");
        let state = root.join("state");
        let home = root.join("home");
        ensure_private_dir(&data)?;
        ensure_private_dir(&state)?;
        ensure_private_dir(&home)?;
        let pile = data.join("self.pile");
        fs::write(&pile, b"")?;

        let signer = [7u8; 32];
        let persona = *genid();
        let old_ws = *genid();
        let new_ws = *genid();
        let name = "reconcile-zooid";
        let zooid = root.join("fake-zooid");
        fs::write(&zooid, "#!/bin/sh\nexit 0\n")?;

        let runs = Arc::new(ParentedRuns::default());
        let run1 = *genid();
        let delivery_old = SpawnDelivery::new(
            &data,
            &pile,
            signer,
            old_ws,
            &state,
            Box::new(|| Ok([1u8; 32])),
            runs.clone(),
        )?;
        let child = Child {
            name,
            run: run1,
            persona,
            provider: Provider::Agy,
            transcript_root: &home,
            zooid: &zooid,
            zooid_args: &[],
            addressed_only: false,
        };
        delivery_old.provision(&child)?;

        // Record an old fenced Prepared offer + matching Offered ledger entry
        // under old_ws.
        let binding1 = *genid();
        let deliv1 = *genid();
        let conv1 = "conv-old-1";
        let report1 = "old news for run1";
        let handoff = Handoff::new(&state, name);
        handoff.open(run1, 0)?;
        assert_eq!(
            handoff.deliver(Offer {
                delivery: deliv1,
                binding: binding1,
                run: run1,
                conversation: conv1.into(),
                from: 0,
                report: report1.into(),
                state: OfferState::Prepared,
            })?,
            Answer::Pending
        );
        let owner_dir = data.join("orient");
        let orig_binding = Binding {
            id: binding1,
            workspace: old_ws,
            persona,
            run: Some(run1),
            conversation: conv1.into(),
        };
        let orig_entry = DeliveryEntry {
            delivery: deliv1,
            binding: orig_binding.clone(),
            claim: PresentationClaim {
                observer: persona,
                collection: triblespace::core::collection::CollectionHandle::new([1u8; 32]),
                events: vec![*genid()],
                habits: Vec::new(),
                messages_only: true,
            },
            report: report1.into(),
            claimed_at: 1_766_600_000,
            state: DeliveryState::Offered,
            withdrawal: None,
        };
        let ledger = DeliveryLedger::open(&owner_dir, &pile, persona)?;
        ledger.offer(&orig_entry)?;

        // Rotate profile to new_ws (different workspace & receipt root).
        let delivery_new = SpawnDelivery::new(
            &data,
            &pile,
            signer,
            new_ws,
            &state,
            Box::new(|| Ok([2u8; 32])),
            runs.clone(),
        )?;
        delivery_new.provision(&child)?;

        let make_args = |ws: Id, b: Id, d: Id, r: Id, c: &str| -> Vec<std::ffi::OsString> {
            vec![
                "--data-dir".into(),
                data.clone().into(),
                "--profile".into(),
                name.into(),
                "--delivery".into(),
                format!("{d:x}").into(),
                "--binding".into(),
                format!("{b:x}").into(),
                "--workspace".into(),
                format!("{ws:x}").into(),
                "--run".into(),
                format!("{r:x}").into(),
                "--conversation".into(),
                c.into(),
            ]
        };

        // 1. Live custody refuses reconciliation.
        assert!(reconcile_prepared_command(&make_args(old_ws, binding1, deliv1, run1, conv1)).is_err());

        // Fence run1 (live = None).
        handoff.close(run1)?;

        // 2. Existing native refusal: DeliveryLedger::refuse_if_held still
        // refuses and Handoff::deliver on a new run still answers Held.
        assert!(DeliveryLedger::refuse_if_held(&owner_dir, &pile, persona).is_err());
        let probe_run = *genid();
        assert_eq!(
            handoff.deliver(Offer {
                delivery: *genid(),
                binding: *genid(),
                run: probe_run,
                conversation: "conv-probe".into(),
                from: 0,
                report: "blocked".into(),
                state: OfferState::Prepared,
            })?,
            Answer::Held
        );

        // 3. Wrong workspace (new_ws instead of old_ws) or busy OwnerLock refuses.
        assert!(reconcile_prepared_command(&make_args(new_ws, binding1, deliv1, run1, conv1)).is_err());
        {
            let _held = OwnerLock::acquire(&owner_dir, &pile, persona)?;
            assert!(
                reconcile_prepared_command(&make_args(old_ws, binding1, deliv1, run1, conv1))
                    .is_err()
            );
        }

        // 4. Simulate interruption after sidecar withdraws, before ledger writes:
        // sidecar = Withdrawn, ledger = Offered.
        handoff.withdraw_fenced_prepared(binding1, deliv1, run1, conv1, report1)?;
        assert_eq!(handoff.offer()?.unwrap().state, OfferState::Withdrawn);
        assert_eq!(ledger.get(deliv1)?.unwrap().state, DeliveryState::Offered);

        // 5. Explicit reconciliation retries (Withdrawn, Offered) -> (Withdrawn, Withdrawn).
        reconcile_prepared_command(&make_args(old_ws, binding1, deliv1, run1, conv1))?;
        // Idempotent repeat succeeds.
        reconcile_prepared_command(&make_args(old_ws, binding1, deliv1, run1, conv1))?;

        // 6. Cold reopen verifies zero unresolved ledger entries and Withdrawn sidecar.
        let reopened_ledger = DeliveryLedger::open(&owner_dir, &pile, persona)?;
        assert!(reopened_ledger.unresolved()?.is_empty());
        let saved = reopened_ledger.get(deliv1)?.unwrap();
        assert_eq!(saved.state, DeliveryState::Withdrawn);
        assert!(
            saved
                .withdrawal
                .as_deref()
                .is_some_and(|w| w.contains(&format!("{binding1:x}")))
        );
        let reopened_handoff = Handoff::new(&state, name);
        assert_eq!(reopened_handoff.offer()?.unwrap().state, OfferState::Withdrawn);

        // 7. A fresh run on new_ws can now prepare a new offer cleanly.
        let run2 = *genid();
        reopened_handoff.open(run2, 0)?;
        assert_eq!(
            reopened_handoff.deliver(Offer {
                delivery: *genid(),
                binding: *genid(),
                run: run2,
                conversation: "conv-new-2".into(),
                from: 0,
                report: "fresh news".into(),
                state: OfferState::Prepared,
            })?,
            Answer::Pending
        );
        reopened_handoff.close(run2)?;
        Ok(())
    }

}
