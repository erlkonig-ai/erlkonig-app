//! The node's key files across the /38 key switch.
//!
//! `trible pile signing-key switch` moves the node's legacy Ed25519 key from
//! `self.key` to `self.ed25519.key` and the prepared ML-DSA-44 key from
//! `self.key.next` to `self.key`. This module reads which of those layouts a
//! node's key directory holds, never by file name alone, and changes nothing:
//!
//! - **unswitched**: `self.key` is the untyped legacy Ed25519 key and neither
//!   other name exists. It signs pile content as it always has; resident work
//!   and MCP run as before; only the /38 sync owner refuses to start, with
//!   the endpoint loader's diagnostic naming `signing-key switch`.
//! - **switched**: `self.key` is a typed ML-DSA-44 key and `self.ed25519.key`
//!   the retained legacy Ed25519 key. The sync owner's endpoint and its
//!   keyed [`SyncAuthority`] are `self.key`; pile content keeps being signed,
//!   explicitly as legacy, by `self.ed25519.key` until the keyed writer
//!   exists. The retained key is never the peer's sync authority.
//! - **interrupted**: a switch was started and not finished
//!   (`self.key.next` still present, or `self.key` absent beside the other
//!   two). Resident work continues with the legacy Ed25519 key wherever the
//!   switch left it; /38 sync refuses until the switch is finished or rolled
//!   back.
//!
//! A typed ML-DSA-44 `self.key` with no retained `self.ed25519.key` (a fresh
//! typed-only layout) is refused as a missing dependency of the legacy
//! content path: nothing is generated or substituted for it. Anything else
//! is refused.

use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use triblespace::core::signing::SCHEME_ML_DSA_44;
use triblespace::core::signing_key_file::switch::{NEXT_NAME, RETIRED_NAME};
use triblespace::core::signing_key_file::{self, LoadedKey};
use triblespace_net::host::SyncAuthority;

/// The switch command, as diagnostics name it.
pub const SWITCH: &str = "trible pile signing-key switch";

/// Which key layout a node's key directory holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyLayout {
    /// `self.key` is the untyped legacy Ed25519 key; no switch has started.
    Unswitched,
    /// `self.key` is the typed ML-DSA-44 key; `retained` is the legacy
    /// Ed25519 key the switch moved aside.
    Switched { retained: PathBuf },
    /// A switch is unfinished. `content` holds the legacy Ed25519 key.
    Interrupted { content: PathBuf, state: String },
}

impl KeyLayout {
    /// The legacy Ed25519 key file that signs pile content.
    pub fn content_key(&self, key: &Path) -> PathBuf {
        match self {
            Self::Unswitched => key.to_owned(),
            Self::Switched { retained } => retained.clone(),
            Self::Interrupted { content, .. } => content.clone(),
        }
    }
}

fn sibling(key: &Path, name: &str) -> PathBuf {
    key.with_file_name(name)
}

fn load(path: &Path) -> Result<Option<LoadedKey>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(Some(signing_key_file::load_any(path)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow!("cannot inspect {}: {error}", path.display())),
    }
}

fn legacy(path: &Path, key: &Option<LoadedKey>) -> Result<()> {
    match key {
        Some(LoadedKey::Legacy(_)) => Ok(()),
        Some(LoadedKey::Typed(_)) => bail!(
            "{} is a typed key, not the retained legacy Ed25519 key the switch leaves there; \
             this key layout is refused and nothing was changed",
            path.display()
        ),
        None => unreachable!("only a present key is checked"),
    }
}

/// Read the layout of the node key directory holding `key` (`self.key`).
/// Nothing is written, created or moved.
pub fn classify(key: &Path) -> Result<KeyLayout> {
    let _ = (load, legacy, sibling, SCHEME_ML_DSA_44, NEXT_NAME, RETIRED_NAME, key);
    Ok(KeyLayout::Unswitched) // red stub
}

/// The legacy Ed25519 key file that signs the node's pile content, for any
/// layout the app runs with.
pub fn content_key(key: &Path) -> Result<PathBuf> {
    Ok(classify(key)?.content_key(key))
}

/// The /38 endpoint identity and keyed sync authority of a switched node.
pub fn sync_identity(key: &Path) -> Result<(iroh_base::MlDsa44SecretKey, SyncAuthority)> {
    let _ = key;
    bail!("red stub")
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::signing::SCHEME_ML_DSA_44;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn an_unswitched_node_runs_resident_and_its_sync_names_the_switch() {
        let dir = dir();
        let key = dir.path().join("self.key");
        signing_key_file::init(&key).unwrap();
        assert_eq!(classify(&key).unwrap(), KeyLayout::Unswitched);
        assert_eq!(content_key(&key).unwrap(), key);
        let refusal = format!("{:#}", sync_identity(&key).unwrap_err());
        assert!(refusal.contains("signing-key switch"), "{refusal}");
    }

    #[test]
    fn a_switched_node_syncs_as_its_typed_key_and_signs_content_with_the_retained_one() {
        let dir = dir();
        let key = dir.path().join("self.key");
        let retained = dir.path().join(RETIRED_NAME);
        let legacy = signing_key_file::init(&retained).unwrap();
        let typed = signing_key_file::init_typed(&key, SCHEME_ML_DSA_44).unwrap();
        assert_eq!(
            classify(&key).unwrap(),
            KeyLayout::Switched {
                retained: retained.clone()
            }
        );
        assert_eq!(content_key(&key).unwrap(), retained);
        assert_eq!(
            signing_key_file::load_existing(&content_key(&key).unwrap())
                .unwrap()
                .verifying_key(),
            legacy.verifying_key()
        );
        let (identity, authority) = sync_identity(&key).unwrap();
        assert_eq!(
            *identity.endpoint_id().as_bytes(),
            signing_key_file::signer_handle(&typed)
        );
        assert_eq!(
            authority,
            SyncAuthority::keyed(&typed.public_key()).unwrap(),
            "the peer's authority is the typed key, never the retained Ed25519 one"
        );
    }

    #[test]
    fn a_typed_only_node_is_a_missing_legacy_dependency_not_an_unswitched_one() {
        let dir = dir();
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44).unwrap();
        let refusal = format!("{:#}", classify(&key).unwrap_err());
        assert!(refusal.contains("legacy content path"), "{refusal}");
        assert!(refusal.contains("Nothing was generated"), "{refusal}");
        assert!(!dir.path().join(RETIRED_NAME).exists());
    }

    #[test]
    fn an_interrupted_switch_is_its_own_state() {
        let dir = dir();
        let key = dir.path().join("self.key");
        let retained = dir.path().join(RETIRED_NAME);
        let next = dir.path().join(NEXT_NAME);
        signing_key_file::init(&key).unwrap();
        signing_key_file::init_typed(&next, SCHEME_ML_DSA_44).unwrap();
        // State 1: the old key still active, the new one prepared.
        let layout = classify(&key).unwrap();
        assert!(
            matches!(&layout, KeyLayout::Interrupted { content, .. } if *content == key),
            "{layout:?}"
        );
        // State 3: the old key moved aside, the new one not yet in place.
        std::fs::rename(&key, &retained).unwrap();
        let layout = classify(&key).unwrap();
        assert!(
            matches!(&layout, KeyLayout::Interrupted { content, .. } if *content == retained),
            "{layout:?}"
        );
        let refusal = format!("{:#}", sync_identity(&key).unwrap_err());
        assert!(
            refusal.contains("unfinished") && refusal.contains("switch run"),
            "{refusal}"
        );
        assert!(!refusal.contains("untyped legacy"), "{refusal}");
    }
}
