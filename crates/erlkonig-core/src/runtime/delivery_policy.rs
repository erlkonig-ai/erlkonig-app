//! The trusted provider launcher provisions one child in a private node directory.
//! Neither HTTP nor ordinary MCP credentials can create or replace a binding.
use super::delivery_authority::{DeliveryCredential, DeliveryIdentity};
use crate::{local_files::LocalFile, status::write_atomic};
use anyhow::{Context, Result, bail, ensure};
use faculties::mcp::delivery::Binding;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use triblespace::core::id::{Id, genid};

pub(super) const POLICY: &str = "delivery-policy.json";
pub(super) const GRANT: &str = "delivery-grant.json";
#[cfg(unix)]
pub(super) const ADAPTER_SWITCH: &str = "pending-adapter.sha256";
/// The grant's lock: its writers hold it exclusively, dispatch shared.
pub(super) const GRANT_LOCK: &str = "delivery-grant.lock";
pub(super) const PROFILES: &str = "delivery-profiles";
const MAX_FILE: usize = 32768;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Provider {
    ClaudeChannel,
    CodexAppServer,
    /// Spawn owns provider evidence; this node only speaks deliver/lookup.
    #[serde(alias = "spawn-agy")]
    Spawn,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    provider: Provider,
    expected_signer: String,
    workspace: String,
    persona: String,
    receipt_root: String,
    #[serde(default, deserialize_with = "present_string")]
    trusted_habit_root: Option<String>,
    owner_dir: PathBuf,
    pause_files: Vec<PathBuf>,
    #[serde(default)]
    adapter: Option<PathBuf>,
    /// A Spawn Agy profile the node provisioned for a child it parents:
    /// selected only for a run this node process committed.
    #[serde(default)]
    parented: bool,
}

fn present_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    policy_sha256: String,
    binding: String,
    workspace: String,
    persona: String,
    #[serde(deserialize_with = "Option::<String>::deserialize")]
    run: Option<String>,
    conversation: String,
    credential_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spawn: Option<SpawnGrant>,
}

/// Spawn-only proof issued atomically with the current grant. Legacy grant
/// JSON retains its exact fields.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnGrant {
    profile_dir: PathBuf,
    adapter_sha256: String,
    predecessor: Option<Predecessor>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Predecessor {
    binding: String,
    run: String,
    conversation: String,
}

pub(super) fn adapter_digest(path: &Path) -> Result<String> {
    let path = fs::canonicalize(path)?;
    let bytes = LocalFile::open(&path)?.read(2 * 1024 * 1024)?;
    Ok(hex::encode(Sha256::digest(&*bytes)))
}

fn id(s: &str) -> Result<Id> {
    Id::from_hex(s).context("invalid delivery identity")
}

fn private_dir(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "an absolute private directory is required"
    );
    let m = fs::symlink_metadata(path)?;
    ensure!(
        m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0,
        "delivery directory must be private and user-owned"
    );
    Ok(())
}

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn profile_dir(dir: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
        "invalid local delivery profile name"
    );
    private_dir(dir)?;
    let profiles = dir.join(PROFILES);
    private_dir(&profiles)?;
    let profile = profiles.join(name);
    private_dir(&profile)?;
    Ok(profile)
}

/// What a bind replaces.
enum Replaces<'a> {
    /// The trusted launch hook's `--replaces`: exactly this one is saved.
    Exactly(Option<Id>),
    /// A node-owned run: the binding saved when it was committed, or the
    /// run's own.
    Issued(Option<Id>, Option<&'a Binding>),
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Provisioned {
    pub(super) provider: Provider,
    pub(super) dir: PathBuf,
    pub(super) digest: [u8; 32],
    pub(super) workspace: Id,
    pub(super) persona: Id,
    pub(super) receipt_root: [u8; 32],
    pub(super) trusted_habit_root: Option<[u8; 32]>,
    pub(super) owner_dir: PathBuf,
    pub(super) adapter: Option<PathBuf>,
    /// Provisioned by the node for an agy child it parents.
    pub(super) parented: bool,
    pause_files: Vec<PathBuf>,
}

impl Provisioned {
    pub(super) fn discover(dir: &Path, signer: [u8; 32]) -> (Vec<Self>, Vec<String>) {
        let mut policies = BTreeMap::new();
        let mut duplicates = BTreeSet::new();
        let mut problems = Vec::new();
        let mut add = |policy: Result<Option<Self>>| match policy {
            Ok(Some(policy)) => {
                let persona = policy.persona;
                if policies.insert(persona, policy).is_some() {
                    duplicates.insert(persona);
                }
            }
            Ok(None) => {}
            Err(error) => problems.push(format!("Delivery profile refresh: {error:#}")),
        };
        add(Self::load(dir, Some(signer)));
        let profiles = dir.join(PROFILES);
        let entries = (|| {
            if !present(&profiles)? {
                return Ok(None);
            }
            private_dir(&profiles)?;
            Ok(Some(fs::read_dir(&profiles)?))
        })();
        match entries {
            Ok(Some(entries)) => {
                for entry in entries {
                    add((|| {
                        let name = entry?.file_name();
                        let name = name.to_str().context("invalid delivery profile name")?;
                        let path = profile_dir(dir, name)?;
                        Self::load(&path, Some(signer))
                    })());
                }
            }
            Ok(None) => {}
            Err(error) => add(Err(error)),
        }
        for persona in duplicates {
            policies.remove(&persona);
            problems.push(format!(
                "Multiple local delivery profiles for recipient {persona:x}"
            ));
        }
        problems.sort();
        problems.dedup();
        (policies.into_values().collect(), problems)
    }

    pub(super) fn load(dir: &Path, signer: Option<[u8; 32]>) -> Result<Option<Self>> {
        if !present(&dir.join(POLICY))? {
            return Ok(None);
        }
        private_dir(dir)?;
        let bytes = LocalFile::open(&dir.join(POLICY))?
            .require_private()?
            .read(MAX_FILE)?;
        let p: Policy = serde_json::from_slice(&bytes).context("invalid local delivery policy")?;
        ensure!(
            matches!(
                (p.provider, &p.adapter),
                (Provider::ClaudeChannel, None)
                    | (Provider::CodexAppServer | Provider::Spawn, Some(_))
            ) && p.adapter.as_ref().is_none_or(|p| p.is_absolute()),
            "delivery provider and its local adapter must agree"
        );
        let mut expected = [0u8; 32];
        hex::decode_to_slice(&p.expected_signer, &mut expected)?;
        ensure!(
            signer.is_none_or(|s| s == expected),
            "delivery policy signer mismatch"
        );
        private_dir(&p.owner_dir)?;
        ensure!(
            p.pause_files.iter().all(|p| p.is_absolute()),
            "pause paths must be absolute"
        );
        ensure!(
            !p.parented || p.provider == Provider::Spawn,
            "only a Spawn Agy profile is parented by the node"
        );
        let mut receipt_root = [0; 32];
        hex::decode_to_slice(&p.receipt_root, &mut receipt_root)?;
        let trusted_habit_root = p
            .trusted_habit_root
            .map(|text| -> Result<_> {
                let mut raw = [0; 32];
                hex::decode_to_slice(&text, &mut raw)?;
                ensure!(
                    hex::encode(raw) == text,
                    "trusted_habit_root must be 64 lowercase hexadecimal digits"
                );
                Ok(raw)
            })
            .transpose()?;
        let workspace = id(&p.workspace)?;
        let persona = id(&p.persona)?;
        ensure!(
            p.workspace == format!("{workspace:x}") && p.persona == format!("{persona:x}"),
            "delivery policy workspace and persona must be 32 lowercase hexadecimal digits"
        );
        Ok(Some(Self {
            provider: p.provider,
            dir: fs::canonicalize(dir)?,
            digest: Sha256::digest(&*bytes).into(),
            workspace,
            persona,
            receipt_root,
            trusted_habit_root,
            owner_dir: p.owner_dir,
            adapter: p.adapter,
            parented: p.parented,
            pause_files: p.pause_files,
        }))
    }

    fn active(&self) -> Result<bool> {
        self.active_but(None)
    }

    /// Whether nothing pauses the profile but `lifted`, which the caller
    /// lifts itself.
    fn active_but(&self, lifted: Option<&Path>) -> Result<bool> {
        private_dir(&self.dir)?;
        let bytes = LocalFile::open(&self.dir.join(POLICY))?
            .require_private()?
            .read(MAX_FILE)?;
        ensure!(
            Sha256::digest(&*bytes)[..] == self.digest,
            "delivery policy changed"
        );
        for path in &self.pause_files {
            if Some(path.as_path()) != lifted && present(path)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn saved_grant(&self) -> Result<Option<Grant>> {
        let path = self.dir.join(GRANT);
        if !present(&path)? {
            return Ok(None);
        }
        let bytes = LocalFile::open(&path)?.require_private()?.read(MAX_FILE)?;
        let grant: Grant =
            serde_json::from_slice(&bytes).context("invalid local delivery grant")?;
        Ok(Some(grant))
    }

    fn authorized(&self, grant: &Grant) -> Result<bool> {
        Ok(grant.policy_sha256 == hex::encode(self.digest)
            && id(&grant.workspace)? == self.workspace
            && id(&grant.persona)? == self.persona
            && match self.provider {
                Provider::Spawn => grant.run.is_some() && grant.spawn.is_some(),
                _ => grant.spawn.is_none(),
            })
    }

    fn grant(&self) -> Result<Option<Grant>> {
        if self.active()?
            && let Some(grant) = self.saved_grant()?
            && self.authorized(&grant)?
        {
            return Ok(Some(grant));
        }
        Ok(None)
    }

    fn identity(&self, grant: Grant) -> Result<DeliveryIdentity> {
        Ok(DeliveryIdentity {
            binding: id(&grant.binding)?,
            workspace: self.workspace,
            persona: self.persona,
            run: grant.run.as_deref().map(id).transpose()?,
            conversation: grant.conversation,
        })
    }

    pub(super) fn current(&self) -> Result<Option<DeliveryIdentity>> {
        self.grant()?.map(|g| self.identity(g)).transpose()
    }

    pub(super) fn resolve(&self, secret: &str) -> Result<Option<DeliveryIdentity>> {
        let Some(g) = self.grant()? else {
            return Ok(None);
        };
        let Some(digest) = g.credential_digest.as_ref() else {
            return Ok(None);
        };
        let digest = blake3::Hash::from_hex(digest)?;
        if digest != blake3::hash(secret.as_bytes()) {
            return Ok(None);
        }
        Ok(Some(self.identity(g)?))
    }

    /// The grant can outlast the policy that authorized it if the owner
    /// stops between provisioning a new adapter and binding the child.
    /// A retry must match the exact transition the first attempt checked.
    /// The grant itself is unchanged, so a rollback can still read it.
    #[cfg(unix)]
    pub(super) fn prior_adapter(
        &self,
        next: [u8; 32],
        recipient: &[u8],
    ) -> Result<Option<(Binding, String, [u8; 32])>> {
        let Some(old) = self.saved_grant()? else {
            return Ok(None);
        };
        if !self.parented {
            return Ok(None);
        }
        let Some(proof) = &old.spawn else {
            return Ok(None);
        };
        if proof.profile_dir != self.dir {
            return Ok(None);
        }
        let retry = self.digest == next;
        if self.authorized(&old)? {
            if retry {
                return Ok(None); // Ordinary launch with unchanged policy.
            }
        } else if !retry {
            return Ok(None);
        }
        let transition: [u8; 32] = Sha256::new()
            .chain_update(next)
            .chain_update(Sha256::digest(serde_json::to_vec(&old)?))
            .chain_update(recipient)
            .finalize()
            .into();
        if retry {
            let path = self.dir.join(ADAPTER_SWITCH);
            if !present(&path)?
                || LocalFile::open(&path)?
                    .require_private()?
                    .read(32)?
                    .as_slice()
                    != transition
            {
                return Ok(None);
            }
        }
        let digest = proof.adapter_sha256.clone();
        Ok(Some((self.identity(old)?.into(), digest, transition)))
    }

    fn predecessor_binding(&self, previous: &Predecessor) -> Result<Binding> {
        Ok(Binding {
            id: id(&previous.binding)?,
            workspace: self.workspace,
            persona: self.persona,
            run: Some(id(&previous.run)?),
            conversation: previous.conversation.clone(),
        })
    }

    pub(super) fn adapter_authority(
        &self,
        binding: &Binding,
    ) -> Result<(Option<String>, Option<Binding>)> {
        if self.provider != Provider::Spawn {
            return Ok((None, None));
        }
        let grant = self
            .grant()?
            .context("Spawn Agy grant is no longer authorized")?;
        ensure!(
            Binding::from(self.identity(grant.clone())?) == *binding,
            "Spawn Agy grant no longer names this binding"
        );
        let spawn = grant
            .spawn
            .context("Spawn Agy binding has no adapter attestation")?;
        ensure!(
            spawn.profile_dir == self.dir,
            "Spawn Agy grant belongs to another profile"
        );
        let predecessor = spawn
            .predecessor
            .map(|previous| -> Result<_> {
                let previous = self.predecessor_binding(&previous)?;
                ensure!(
                    previous.id != binding.id,
                    "Spawn Agy predecessor repeats the active binding"
                );
                Ok(previous)
            })
            .transpose()?;
        Ok((Some(spawn.adapter_sha256), predecessor))
    }

    fn bind(
        &self,
        conversation: &str,
        run: Option<Id>,
        replaces: Option<Id>,
        output: Option<&Path>,
    ) -> Result<Id> {
        self.bind_with(
            conversation,
            run,
            Replaces::Exactly(replaces),
            output,
            None,
            |publish| publish(),
        )
    }

    /// The node's own bind of the Spawn Agy child `run` it parents, told
    /// the conversation by the run's claimed feeder. `predecessor` is the
    /// binding saved when the run was committed: only that is replaced, or
    /// the run's own binding renewed; a grant issued meanwhile is never
    /// adopted. `resumes`, one of the profile's pause files, is lifted with
    /// the grant's publication: the node pauses a profile at its run's end
    /// and only the successor's bind resumes it. `publish` is handed the
    /// publication, under the grant's lock, to run it under the run's
    /// custody.
    pub(super) fn bind_run(
        &self,
        conversation: &str,
        run: Id,
        predecessor: Option<Id>,
        pending: Option<&Binding>,
        resumes: &Path,
        publish: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    ) -> Result<Id> {
        ensure!(
            self.pause_files.iter().any(|path| path == resumes),
            "{} is not a pause file of this profile",
            resumes.display()
        );
        self.bind_with(
            conversation,
            Some(run),
            Replaces::Issued(predecessor, pending),
            None,
            Some(resumes),
            publish,
        )
    }

    /// The binding of the grant saved, paused or not: what a run committed
    /// now replaces. The caller holds [`GRANT_LOCK`].
    pub(super) fn saved_binding(&self) -> Result<Option<Id>> {
        self.saved_grant()?
            .map(|grant| id(&grant.binding))
            .transpose()
    }

    fn bind_with(
        &self,
        conversation: &str,
        run: Option<Id>,
        replaces: Replaces<'_>,
        output: Option<&Path>,
        resumes: Option<&Path>,
        publish: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    ) -> Result<Id> {
        ensure!(
            !conversation.is_empty()
                && conversation.len() <= 4096
                && !conversation.chars().any(char::is_control),
            "invalid conversation locator"
        );
        ensure!(
            output.is_some() == self.adapter.is_none(),
            "Claude needs a new credential file; Codex uses node-owned dispatch"
        );
        ensure!(
            self.provider != Provider::Spawn || run.is_some(),
            "Spawn Agy delivery requires an exact run"
        );
        if let Some(output) = output {
            let parent = output.parent().context("missing credential parent")?;
            private_dir(parent)?;
            ensure!(
                fs::canonicalize(parent)? != fs::canonicalize(&self.dir)?,
                "use a separate private child directory for its credential"
            );
        }
        let _lock = super::lease(&self.dir.join(GRANT_LOCK))?;
        ensure!(self.active_but(resumes)?, "delivery is paused");
        let old = self.saved_grant()?;
        let current = old.as_ref().map(|g| id(&g.binding)).transpose()?;
        let pending = match replaces {
            Replaces::Exactly(replaces) => {
                ensure!(current == replaces, "delivery binding predecessor mismatch");
                None
            }
            Replaces::Issued(predecessor, pending) => {
                let own = match &old {
                    Some(grant) => {
                        self.authorized(grant)?
                            && grant.run.as_deref().map(id).transpose()? == run
                            && grant.conversation == conversation
                    }
                    None => false,
                };
                ensure!(
                    current == predecessor || own,
                    "the saved delivery binding was issued after this run was committed; \
                     nothing is bound"
                );
                pending
            }
        };
        let replaces = current;
        let binding = match &old {
            Some(grant)
                if self.authorized(&grant)?
                    && grant.run.as_deref().map(id).transpose()? == run
                    && grant.conversation == conversation =>
            {
                id(&grant.binding)?
            }
            _ => *genid(),
        };
        let spawn = if self.provider != Provider::Spawn {
            None
        } else if replaces == Some(binding) {
            // A reauthorization of the same tuple cannot change what was
            // attested when its outstanding offer was first sent.
            old.as_ref().and_then(|grant| grant.spawn.clone())
        } else {
            let adapter = self
                .adapter
                .as_deref()
                .context("missing Spawn Agy adapter")?;
            let adapter_sha256 = adapter_digest(adapter)?;
            let predecessor = match old {
                Some(old)
                    if self.authorized(&old)?
                        && old.spawn.as_ref().is_some_and(|proof| {
                            proof.profile_dir == self.dir && proof.adapter_sha256 == adapter_sha256
                        }) =>
                {
                    // A second restart may overtake recovery. Keep the
                    // already attested predecessor only for its exact
                    // outstanding claim. Never infer authority from a file.
                    match (old.spawn.and_then(|s| s.predecessor), pending) {
                        (Some(prior), Some(held)) if self.predecessor_binding(&prior)? == *held => {
                            Some(prior)
                        }
                        _ => Some(Predecessor {
                            binding: old.binding,
                            run: old.run.context("missing Spawn Agy predecessor run")?,
                            conversation: old.conversation,
                        }),
                    }
                }
                _ => None,
            };
            Some(SpawnGrant {
                profile_dir: self.dir.clone(),
                adapter_sha256,
                predecessor,
            })
        };
        let token = output.map(|_| DeliveryCredential::fresh()).transpose()?;
        let grant = Grant {
            policy_sha256: hex::encode(self.digest),
            binding: format!("{binding:x}"),
            workspace: format!("{:x}", self.workspace),
            persona: format!("{:x}", self.persona),
            run: run.map(|r| format!("{r:x}")),
            conversation: conversation.to_owned(),
            credential_digest: token
                .as_ref()
                .map(|t| blake3::hash(t.secret().as_bytes()).to_hex().to_string()),
            spawn,
        };
        let bytes = serde_json::to_vec(&grant)?;
        // Never overwrite another child's credential, a ledger file or the policy.
        if let Some((output, token)) = output.zip(token) {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(output)?;
            f.write_all(token.secret().as_bytes())?;
            f.sync_all()?;
            fs::File::open(output.parent().context("missing credential parent")?)?.sync_all()?;
        }
        publish(&mut || {
            ensure!(self.active_but(resumes)?, "delivery is paused");
            write_atomic(&self.dir.join(GRANT), &bytes)?;
            if let Some(resumes) = resumes {
                match fs::remove_file(resumes) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error).context("resume the profile");
                    }
                    _ => {}
                }
            }
            fs::File::open(&self.dir)?.sync_all()?;
            Ok(())
        })?;
        Ok(binding)
    }
}

/// Trusted local launch hook. Prints only the stable binding id for fencing.
pub fn bind_command(args: &[OsString]) -> Result<()> {
    let usage = "delivery-bind --data-dir DIR [--profile NAME] --conversation ID [--credential-file NEW_PATH] [--run ID] [--replaces BINDING] (claude-channel requires --credential-file; both adapters omit it; spawn requires --run)";
    let mut args = args.iter();
    let mut dir = None;
    let mut profile = None;
    let mut conversation = None;
    let mut file = None;
    let mut run = None;
    let mut replaces = None;
    while let Some(key) = args.next() {
        let value = args.next().context(usage)?;
        match key.to_str() {
            Some("--data-dir") if dir.is_none() => dir = Some(Path::new(value)),
            Some("--profile") if profile.is_none() => {
                profile = Some(value.to_str().context(usage)?)
            }
            Some("--conversation") if conversation.is_none() => {
                conversation = Some(value.to_str().context(usage)?)
            }
            Some("--credential-file") if file.is_none() => file = Some(Path::new(value)),
            Some("--run") if run.is_none() => run = Some(id(value.to_str().context(usage)?)?),
            Some("--replaces") if replaces.is_none() => {
                replaces = Some(id(value.to_str().context(usage)?)?)
            }
            _ => bail!(usage),
        }
    }
    let dir = dir.context(usage)?;
    let named = profile.map(|name| profile_dir(dir, name)).transpose()?;
    let policy = Provisioned::load(named.as_deref().unwrap_or(dir), None)?
        .context("no local delivery policy")?;
    let binding = policy.bind(conversation.context(usage)?, run, replaces, file)?;
    println!("{binding:x}");
    Ok(())
}

/// Explicit operator reconciliation for an exact fenced `Prepared` + `Offered`
/// Spawn delivery pair with no live custody. Verifies the original binding
/// tuple across the ledger and handoff sidecar without bypassing native
/// delivery authority.
pub fn reconcile_prepared_command(args: &[OsString]) -> Result<()> {
    let usage = "delivery-reconcile --data-dir DIR --profile NAME --delivery ID --binding ID --workspace ID --run ID --conversation ID [--pile PATH]";
    if args.len() == 1 && args[0] == "--help" {
        println!("{usage}");
        return Ok(());
    }
    let mut args = args.iter();
    let mut dir = None;
    let mut profile = None;
    let mut delivery = None;
    let mut binding_id = None;
    let mut workspace = None;
    let mut run = None;
    let mut conversation = None;
    let mut explicit_pile = None;
    while let Some(key) = args.next() {
        let value = args.next().context(usage)?;
        match key.to_str() {
            Some("--data-dir") if dir.is_none() => dir = Some(Path::new(value)),
            Some("--profile") if profile.is_none() => {
                profile = Some(value.to_str().context(usage)?)
            }
            Some("--delivery") if delivery.is_none() => {
                delivery = Some(id(value.to_str().context(usage)?)?)
            }
            Some("--binding") if binding_id.is_none() => {
                binding_id = Some(id(value.to_str().context(usage)?)?)
            }
            Some("--workspace") if workspace.is_none() => {
                workspace = Some(id(value.to_str().context(usage)?)?)
            }
            Some("--run") if run.is_none() => run = Some(id(value.to_str().context(usage)?)?),
            Some("--conversation") if conversation.is_none() => {
                conversation = Some(value.to_str().context(usage)?)
            }
            Some("--pile") if explicit_pile.is_none() => explicit_pile = Some(Path::new(value)),
            _ => bail!(usage),
        }
    }
    let dir = dir.context(usage)?;
    ensure!(dir.is_absolute(), "--data-dir must be an absolute path");
    let profile = profile.context(usage)?;
    let delivery = delivery.context(usage)?;
    let binding_id = binding_id.context(usage)?;
    let workspace = workspace.context(usage)?;
    let run = run.context(usage)?;
    let conversation = conversation.context(usage)?;
    ensure!(!conversation.is_empty(), "--conversation must not be empty");

    let (pile, expected_signer) = match explicit_pile {
        Some(path) => {
            ensure!(path.is_absolute(), "--pile must be an absolute path");
            (path.to_path_buf(), None)
        }
        None => {
            let locator_path = dir.join("node.json");
            match fs::read(&locator_path) {
                Ok(bytes) => {
                    let locator: crate::config::NodeLocator = serde_json::from_slice(&bytes)
                        .with_context(|| format!("parse {}", locator_path.display()))?;
                    let binding = locator.binding()?;
                    (binding.pile, Some(binding.signer))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    (dir.join("self.pile"), None)
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("read {}", locator_path.display()));
                }
            }
        }
    };

    let prof_dir = profile_dir(dir, profile)?;
    let policy =
        Provisioned::load(&prof_dir, expected_signer)?.context("no local delivery policy")?;
    ensure!(
        policy.provider == Provider::Spawn && policy.parented,
        "delivery-reconcile applies only to parented Spawn profiles"
    );
    let recipient = faculties::spawn::handoff::Recipient::load(&prof_dir)?;
    ensure!(
        recipient.zooid == profile,
        "profile {profile:?} does not match recipient zooid {:?}",
        recipient.zooid
    );

    let binding = Binding {
        id: binding_id,
        workspace,
        persona: policy.persona,
        run: Some(run),
        conversation: conversation.to_owned(),
    };
    let evidence = format!(
        "explicit original-binding reconciliation of fenced prepared offer: profile={profile}, binding={binding_id:x}, workspace={workspace:x}, run={run:x}, delivery={delivery:x}"
    );
    let owner =
        faculties::orient::delivery::OwnerLock::acquire(&policy.owner_dir, &pile, policy.persona)?;
    let ledger =
        faculties::orient::ledger::DeliveryLedger::open(&policy.owner_dir, &pile, policy.persona)?;
    let handoff = faculties::spawn::handoff::Handoff::new(&recipient.state_dir, &recipient.zooid);
    ledger.reconcile_fenced_prepared(&owner, &binding, delivery, &evidence, |entry| {
        handoff.withdraw_fenced_prepared(
            entry.binding.id,
            entry.delivery,
            entry.binding.run.context("missing original run")?,
            &entry.binding.conversation,
            &entry.report,
        )
    })?;
    println!(
        "{}",
        serde_json::json!({
            "profile": profile,
            "persona": format!("{:x}", policy.persona),
            "delivery": format!("{delivery:x}"),
            "binding": format!("{binding_id:x}"),
            "workspace": format!("{workspace:x}"),
            "run": format!("{run:x}"),
            "conversation": conversation,
            "state": "withdrawn",
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn host_grant_survives_restart_and_rotation_but_respects_scope_and_pause() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("node");
        let owner = tmp.path().join("orient");
        let child = tmp.path().join("child");
        for path in [&dir, &owner, &child] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let pause = tmp.path().join("pause");
        let policy = serde_json::json!({"provider":"claude-channel","expected_signer":hex::encode([1;32]),
            "workspace":format!("{:x}",*genid()),"persona":format!("{:x}",*genid()),
            "receipt_root":hex::encode([2;32]),"owner_dir":owner,"pause_files":[pause]});
        let path = dir.join(POLICY);
        assert!(Provisioned::load(&dir, Some([1; 32])).unwrap().is_none());
        write_atomic(&path, &serde_json::to_vec(&policy).unwrap()).unwrap();
        assert!(Provisioned::load(&dir, Some([9; 32])).is_err());
        let open = || Provisioned::load(&dir, Some([1; 32])).unwrap().unwrap();
        let p = open();
        let output = child.join("first");
        let first = p.bind("conversation-a", None, None, Some(&output)).unwrap();
        let token = crate::credentials::load(&output).unwrap();
        let ident = open().resolve(&token).unwrap().unwrap();
        assert_eq!(ident.binding, first);
        assert_eq!(ident.run, None);
        assert_eq!(ident.conversation, "conversation-a");
        assert!(
            p.bind("conversation-b", None, None, Some(&child.join("bad")))
                .is_err()
        );
        symlink(tmp.path().join("absent"), &pause).unwrap();
        assert!(p.resolve(&token).unwrap().is_none());
        assert!(
            p.bind(
                "conversation-a",
                None,
                Some(first),
                Some(&child.join("paused"))
            )
            .is_err()
        );
        fs::remove_file(pause).unwrap();
        let path2 = child.join("rotated");
        assert_eq!(
            p.bind("conversation-a", None, Some(first), Some(&path2))
                .unwrap(),
            first
        );
        assert!(p.resolve(&token).unwrap().is_none());
        let rotated = crate::credentials::load(&path2).unwrap();
        assert_eq!(p.resolve(&rotated).unwrap(), Some(ident));
        let third = p
            .bind(
                "conversation-a",
                Some(*genid()),
                Some(first),
                Some(&child.join("spawn")),
            )
            .unwrap();
        assert_ne!(third, first);
        assert!(p.resolve(&rotated).unwrap().is_none());
        assert!(
            p.bind("stale", None, Some(first), Some(&child.join("stale")))
                .is_err()
        );
        assert!(p.bind("alias", None, Some(third), Some(&path)).is_err());
        // A reconfigured owner leaves the old grant inactive. Only an explicit
        // replacement naming its actual predecessor can issue the new scope.
        let mut next_policy = policy;
        next_policy["persona"] = serde_json::json!(format!("{:x}", *genid()));
        write_atomic(&path, &serde_json::to_vec(&next_policy).unwrap()).unwrap();
        assert!(p.current().is_err());
        let reopened = open();
        assert!(reopened.current().unwrap().is_none());
        assert!(
            reopened
                .bind("conversation-b", None, None, Some(&child.join("replayed")))
                .is_err()
        );
        assert_ne!(
            reopened
                .bind(
                    "conversation-b",
                    None,
                    Some(third),
                    Some(&child.join("next"))
                )
                .unwrap(),
            third
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(p.current().is_err());
    }

    #[test]
    fn predecessor_authority_requires_same_profile_and_adapter_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("adapter.py");
        fs::write(&path, "original adapter").unwrap();
        let workspace = *genid();
        let persona = *genid();
        let signer = [5; 32];
        let policy = serde_json::to_vec(&json!({
            "provider": "spawn-agy",
            "expected_signer": hex::encode(signer),
            "workspace": format!("{workspace:x}"),
            "persona": format!("{persona:x}"),
            "receipt_root": hex::encode([1; 32]),
            "owner_dir": dir,
            "pause_files": [],
            "adapter": path,
        }))
        .unwrap();
        write_atomic(&dir.join(POLICY), &policy).unwrap();
        let provisioned = Provisioned::load(dir, Some(signer)).unwrap().unwrap();
        let old = provisioned
            .bind("original", Some(*genid()), None, None)
            .unwrap();
        let original = Binding::from(provisioned.current().unwrap().unwrap());
        let next = provisioned
            .bind("successor", Some(*genid()), Some(old), None)
            .unwrap();
        let current = Binding::from(provisioned.current().unwrap().unwrap());
        let (adapter, predecessor) = provisioned.adapter_authority(&current).unwrap();
        assert_eq!(adapter, Some(adapter_digest(&path).unwrap()));
        assert_eq!(predecessor, Some(original));

        let moved = tempfile::tempdir().unwrap();
        fs::set_permissions(moved.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for name in [dir.join(POLICY), dir.join(GRANT)] {
            write_atomic(
                &moved.path().join(name.file_name().unwrap()),
                &fs::read(name).unwrap(),
            )
            .unwrap();
        }
        let alternate = Provisioned::load(moved.path(), Some(signer))
            .unwrap()
            .unwrap();
        assert!(alternate.adapter_authority(&current).is_err());

        fs::write(&path, "different adapter at the original path").unwrap();
        provisioned
            .bind("third", Some(*genid()), Some(next), None)
            .unwrap();
        let third = Binding::from(provisioned.current().unwrap().unwrap());
        let (adapter, predecessor) = provisioned.adapter_authority(&third).unwrap();
        assert_eq!(adapter, Some(adapter_digest(&path).unwrap()));
        assert!(predecessor.is_none());
    }
}
