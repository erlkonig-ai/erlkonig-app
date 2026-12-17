//! Host-local authority supplied by a trusted launch/resume path, never MCP input.
//!
//! This is the injected scratch boundary. It neither discovers a conversation
//! nor treats a node bearer or a readable workspace as permission to deliver.
//! The caller must attest the launch before calling `admit`. Credentials are
//! ephemeral; a Runtime restart requires that trusted path to reauthorize the
//! original stable binding. Delivery/receipt recovery is a separate durable
//! owner and is not reset by credential rotation or replacement here.

use anyhow::{Context, Result, ensure};
use faculties::mcp::delivery::{Binding, DeliveryAuthority, DeliveryRefused};
use std::fmt;
use std::sync::{Arc, Mutex};

use super::delivery_policy::Provisioned;
use triblespace::core::id::Id;
use zeroize::Zeroizing;

#[cfg(test)]
mod integration_tests;

impl From<DeliveryIdentity> for Binding {
    fn from(identity: DeliveryIdentity) -> Self {
        Self {
            id: identity.binding,
            workspace: identity.workspace,
            persona: identity.persona,
            run: identity.run,
            conversation: identity.conversation,
        }
    }
}

/// Resolves current node configuration at every open. It does not retain a
/// workspace route table or substitute the currently selected workspace.
pub(super) struct NodeDeliveryAuthority {
    launch: Source,
    // Only the backing session is shared. Each open pins its own current
    // workspace after checking that binding's grant and receipt root.
    storage: faculties::storage::Storage,
    signer: ed25519_dalek::VerifyingKey,
    node: super::SharedNode,
    /// What selects a profile the node parents.
    parented: Arc<super::parented_runs::ParentedRuns>,
}

pub(super) enum Source {
    Injected(std::sync::Arc<LaunchDeliveryAuthority>),
    Provisioned(Mutex<Vec<Arc<Provisioned>>>),
}

impl NodeDeliveryAuthority {
    pub(super) fn new(
        launch: Source,
        binding: crate::config::NodeBinding,
        node: super::SharedNode,
        parented: Arc<super::parented_runs::ParentedRuns>,
    ) -> Result<Self> {
        let signer = ed25519_dalek::VerifyingKey::from_bytes(&binding.signer)?;
        let storage = faculties::storage::Storage::shared_with_daemon(
            binding.pile.clone(),
            Some(binding.key.clone()),
            Some(signer),
        );
        Self::with_storage(launch, binding, storage, node, parented)
    }

    pub(super) fn with_storage(
        launch: Source,
        binding: crate::config::NodeBinding,
        storage: faculties::storage::Storage,
        node: super::SharedNode,
        parented: Arc<super::parented_runs::ParentedRuns>,
    ) -> Result<Self> {
        let signer = ed25519_dalek::VerifyingKey::from_bytes(&binding.signer)?;
        Ok(Self {
            launch,
            storage,
            signer,
            node,
            parented,
        })
    }

    /// The profile and HTTP workers must both have joined before this call.
    pub(super) fn close(&self) -> Result<()> {
        self.storage.close()
    }

    /// The binding `policy` selects for dispatch, if any: its current
    /// grant, and for a profile the node parents only while the run it
    /// names is committed in this process and holds custody.
    pub(super) fn selected(&self, policy: &Provisioned) -> Result<Option<DeliveryIdentity>> {
        self.parented.selects(policy)
    }

    pub(super) fn handoff(
        &self,
        policy: &Provisioned,
    ) -> Result<faculties::spawn::handoff::Handoff> {
        anyhow::ensure!(
            policy.parented,
            "only parented deliveries have a local handoff"
        );
        let name = policy
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .context("missing parented profile name")?;
        self.parented
            .handoff(name)
            .context("no local handoff directory")
    }

    /// Only the run that replaced this exact grant may look up its offers.
    pub(super) fn rotation(
        &self,
        policy: &Provisioned,
        binding: &Binding,
    ) -> Result<Option<super::parented_runs::Rotation>> {
        if !policy.parented {
            return Ok(None);
        }
        let name = policy
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .context("missing parented profile name")?;
        let issued = self.parented.issued()?;
        let Some(issued) = issued.get(name) else {
            return Ok(None);
        };
        Ok(issued
            .rotation
            .as_ref()
            .filter(|old| {
                old.policy == policy.digest
                    && Some(issued.run) == binding.run
                    && Some(old.binding.id) == issued.predecessor
                    && old.binding.id != binding.id
            })
            .cloned())
    }

    /// Re-read the exact committed run. If it ended during selection, never
    /// turn its restricted feed into an ordinary one.
    pub(super) fn addressed_only(&self, policy: &Provisioned, binding: &Binding) -> Result<bool> {
        if !policy.parented {
            return Ok(false);
        }
        let name = policy
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .context("missing parented profile name")?;
        self.parented
            .issued()?
            .get(name)
            .filter(|issued| Some(issued.run) == binding.run)
            .map(|issued| issued.addressed_only)
            .context("delivery run ended during feed selection")
    }

    pub(super) fn refresh_profiles(&self, policies: Vec<Arc<Provisioned>>) {
        if let Source::Provisioned(snapshot) = &self.launch {
            *snapshot.lock().unwrap_or_else(|e| e.into_inner()) = policies;
        }
    }

    fn profile(&self, binding: &Binding) -> Option<Arc<Provisioned>> {
        let Source::Provisioned(snapshot) = &self.launch else {
            return None;
        };
        snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|p| p.persona == binding.persona && p.workspace == binding.workspace)
            .cloned()
    }

    pub(super) fn authorizes(&self, policy: &Provisioned, binding: &Binding) -> Result<bool> {
        Ok(self.profile(binding).as_deref() == Some(policy)
            && self
                .selected(policy)?
                .is_some_and(|identity| Binding::from(identity) == *binding))
    }
}

impl DeliveryAuthority for NodeDeliveryAuthority {
    fn resolve(&self, credential: &str) -> std::result::Result<Binding, DeliveryRefused> {
        let current = match &self.launch {
            Source::Injected(launch) => launch
                .resolve(credential)
                .map_err(|_| DeliveryRefused::Revoked)?,
            Source::Provisioned(policies) => {
                // A missing or unreadable local grant revokes that recipient.
                // A corrupt peer policy must not revoke a healthy credential.
                let snapshot = policies.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let mut matching = snapshot
                    .iter()
                    .filter(|p| p.adapter.is_none())
                    .filter_map(|p| p.resolve(credential).ok().flatten());
                let first = matching.next();
                if matching.next().is_some() {
                    return Err(DeliveryRefused::Revoked);
                }
                first
            }
        };
        current.map(Into::into).ok_or(DeliveryRefused::Unknown)
    }

    fn scope(&self, binding: &Binding) -> Option<faculties::mcp::delivery::DeliveryScope> {
        let p = self.profile(binding)?;
        Some(faculties::mcp::delivery::DeliveryScope {
            owner_dir: p.owner_dir.clone(),
            habit_root: p
                .trusted_habit_root
                .map(triblespace::core::collection::records::CollectionHandle::new),
        })
    }

    fn open(&self, binding: &Binding) -> Result<faculties::orient::Orient> {
        let policy = match &self.launch {
            Source::Provisioned(_) => {
                let p = self.profile(binding).context("unknown delivery profile")?;
                ensure!(
                    self.authorizes(&p, binding)?,
                    "delivery binding is no longer authorized"
                );
                Some(p)
            }
            Source::Injected(launch) => {
                let state = launch
                    .state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("delivery authority unavailable"))?;
                ensure!(
                    state
                        .current
                        .as_ref()
                        .is_some_and(|current| current.credential.is_some()
                            && Binding::from(current.identity.clone()) == *binding),
                    "delivery binding is no longer authorized"
                );
                None
            }
        };
        let workspace = super::with_node(&self.node, |node| {
            node.config()?.workspace(binding.workspace)
        })?
        .ok_or(faculties::orient::ReceiptRouteWithdrawn)?;
        if let Some(policy) = policy {
            ensure!(
                workspace
                    .routes
                    .get(&faculties::schemas::orient::RECEIPTS_SCOPE_ID)
                    .is_some_and(|root| root.raw == policy.receipt_root),
                "provisioned receipt collection is unavailable"
            );
            if let Some(expected) = policy.trusted_habit_root {
                ensure!(
                    workspace
                        .routes
                        .get(&faculties::schemas::habit::DEFAULT_SCOPE_ID)
                        .is_some_and(|root| root.raw == expected),
                    "locally authorized Habit collection is unavailable"
                );
            }
        }
        let storage = self.storage.clone().with_workspace(
            faculties::workspace::Workspace {
                id: workspace.id,
                anchor: workspace.anchor,
                label: workspace.label,
                routes: workspace.routes,
            },
            self.signer,
        );
        Ok(faculties::orient::Orient::with_storage(storage))
    }
}

/// A stable identity from trusted launch configuration, not a credential and
/// not an HTTP session. The exact workspace is part of the authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryIdentity {
    pub binding: Id,
    pub workspace: Id,
    pub persona: Id,
    pub run: Option<Id>,
    pub conversation: String,
}

/// Never put this value on argv, in a URL, or in diagnostics.
#[derive(Clone)]
pub struct DeliveryCredential(Zeroizing<String>);

impl fmt::Debug for DeliveryCredential {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("DeliveryCredential([REDACTED])")
    }
}

impl DeliveryCredential {
    pub(super) fn fresh() -> Result<Self> {
        let mut bytes = Zeroizing::new([0; 32]);
        getrandom::fill(bytes.as_mut()).context("generate delivery credential")?;
        Ok(Self(Zeroizing::new(hex::encode(&bytes[..]))))
    }

    pub fn secret(&self) -> &str {
        &self.0
    }
}

struct Current {
    identity: DeliveryIdentity,
    replaces: Option<Id>,
    credential: Option<DeliveryCredential>,
}

#[derive(Default)]
struct State {
    current: Option<Current>,
    // Explicit local admission history, not a projection of collection members.
    // Preserves the retained hosted-news expected-predecessor/replay rule.
    superseded_bindings: Vec<Id>,
}

pub struct LaunchDeliveryAuthority {
    persona: Id,
    state: Mutex<State>,
}

impl LaunchDeliveryAuthority {
    pub fn new(persona: Id) -> Self {
        Self {
            persona,
            state: Mutex::new(State::default()),
        }
    }

    /// Only a separately authorized host launch/resume path calls this method.
    /// Like the retained HostedNews admission, replacement names the exact
    /// predecessor; an old handoff cannot take a current conversation back.
    pub fn admit(
        &self,
        identity: DeliveryIdentity,
        replaces: Option<Id>,
    ) -> Result<DeliveryCredential> {
        ensure!(
            identity.persona == self.persona,
            "delivery persona is outside this grant"
        );
        ensure!(
            !identity.conversation.is_empty()
                && identity.conversation.len() <= 4096
                && !identity.conversation.chars().any(char::is_control),
            "invalid delivery conversation locator"
        );
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("delivery authority unavailable"))?;
        if let Some(current) = &state.current {
            if current.identity == identity {
                ensure!(current.replaces == replaces, "stale delivery admission");
                // Repeat admission is idempotent and never revives a revoked grant.
                return current
                    .credential
                    .clone()
                    .context("delivery credential was revoked");
            }
            ensure!(
                current.identity.binding != identity.binding,
                "delivery identity changed without a successor"
            );
        }
        ensure!(
            !state.superseded_bindings.contains(&identity.binding)
                && state
                    .current
                    .as_ref()
                    .map(|current| current.identity.binding)
                    == replaces,
            "stale delivery admission"
        );
        let credential = DeliveryCredential::fresh()?;
        if let Some(old) = state.current.take() {
            state.superseded_bindings.push(old.identity.binding);
        }
        state.current = Some(Current {
            identity,
            replaces,
            credential: Some(credential.clone()),
        });
        Ok(credential)
    }

    /// Invoked again at every externally visible transport boundary, not just
    /// initialize. No client-supplied recipient fields participate in resolution.
    pub fn resolve(&self, secret: &str) -> Result<Option<DeliveryIdentity>> {
        let state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("delivery authority unavailable"))?;
        Ok(state
            .current
            .as_ref()
            .filter(|current| {
                current.credential.as_ref().is_some_and(|credential| {
                    blake3::hash(secret.as_bytes()) == blake3::hash(credential.secret().as_bytes())
                })
            })
            .map(|current| current.identity.clone()))
    }

    /// Rotation is an explicit trusted action. Exact repeated admission does
    /// not implicitly rotate, and a stale launcher cannot rotate a successor.
    pub fn rotate(&self, binding: Id) -> Result<DeliveryCredential> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("delivery authority unavailable"))?;
        let current = state
            .current
            .as_mut()
            .filter(|current| current.identity.binding == binding)
            .context("delivery binding is not current")?;
        let credential = DeliveryCredential::fresh()?;
        current.credential = Some(credential.clone());
        Ok(credential)
    }

    pub fn revoke(&self, binding: Id) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("delivery authority unavailable"))?;
        let current = state
            .current
            .as_mut()
            .filter(|current| current.identity.binding == binding)
            .context("delivery binding is not current")?;
        current.credential = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::id::genid;

    fn identity(persona: Id) -> DeliveryIdentity {
        DeliveryIdentity {
            binding: *genid(),
            workspace: *genid(),
            persona,
            run: Some(*genid()),
            conversation: "session/scratch-only".into(),
        }
    }

    #[test]
    fn delivery_credential_resolves_only_the_exact_trusted_scope() {
        let persona = *genid();
        let authority = LaunchDeliveryAuthority::new(persona);
        let scope = identity(persona);
        assert!(authority.resolve("general-node-bearer").unwrap().is_none());
        let credential = authority.admit(scope.clone(), None).unwrap();
        assert_eq!(
            authority.resolve(credential.secret()).unwrap(),
            Some(scope.clone())
        );
        assert!(
            authority
                .resolve(&format!("{}x", credential.secret()))
                .unwrap()
                .is_none()
        );
        assert!(!format!("{credential:?}").contains(credential.secret()));
        let mut forged = scope.clone();
        forged.workspace = *genid();
        assert!(authority.admit(forged, Some(scope.binding)).is_err());
        assert!(
            authority
                .admit(identity(*genid()), Some(scope.binding))
                .is_err()
        );
    }

    #[test]
    fn delivery_successor_fences_old_credentials_and_replayed_admission() {
        let persona = *genid();
        let authority = LaunchDeliveryAuthority::new(persona);
        let first = identity(persona);
        let old = authority.admit(first.clone(), None).unwrap();
        let second = identity(persona);
        assert!(authority.admit(second.clone(), None).is_err());
        let new = authority
            .admit(second.clone(), Some(first.binding))
            .unwrap();
        assert!(authority.resolve(old.secret()).unwrap().is_none());
        assert_eq!(
            authority.resolve(new.secret()).unwrap(),
            Some(second.clone())
        );
        assert!(authority.admit(first, Some(second.binding)).is_err());
        assert!(authority.rotate(*genid()).is_err());
    }

    #[test]
    fn delivery_rotation_and_revocation_do_not_redefine_the_binding() {
        let persona = *genid();
        let authority = LaunchDeliveryAuthority::new(persona);
        let scope = identity(persona);
        let first = authority.admit(scope.clone(), None).unwrap();
        let repeated = authority.admit(scope.clone(), None).unwrap();
        assert_eq!(first.secret(), repeated.secret());
        let rotated = authority.rotate(scope.binding).unwrap();
        assert!(authority.resolve(first.secret()).unwrap().is_none());
        assert_eq!(
            authority.resolve(rotated.secret()).unwrap(),
            Some(scope.clone())
        );
        authority.revoke(scope.binding).unwrap();
        assert!(authority.resolve(rotated.secret()).unwrap().is_none());
        assert!(authority.admit(scope, None).is_err());
    }
}
