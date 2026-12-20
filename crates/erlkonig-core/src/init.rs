//! Native first-start setup. No CLI invocation or ambient pile/key selection.

use crate::config::Bootstrap;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use triblespace::core::signing_key_file;

pub fn ensure_pile(pile: &Path, create: bool) -> Result<(), String> {
    if create && fs::symlink_metadata(pile).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(
            "the node pile is a symlink; the fixed application root must be a regular file".into(),
        );
    }
    match fs::metadata(pile) {
        Ok(meta) if meta.is_file() => return Ok(()),
        Ok(_) => return Err(format!("{} is not a file", pile.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound && create => {}
        Err(e) => return Err(format!("cannot open pile {}: {e}", pile.display())),
    }
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(pile)
        .map_err(|e| format!("cannot create pile {}: {e}", pile.display()))?;
    Ok(())
}

fn key_file_present(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

pub fn prepare(config: &Bootstrap) -> Result<ed25519_dalek::SigningKey, String> {
    use triblespace::core::signing_key_file::switch::{NEXT_NAME, RETIRED_NAME};
    let has_any_key = key_file_present(&config.key)?
        || key_file_present(&config.key.with_file_name(RETIRED_NAME))?
        || key_file_present(&config.key.with_file_name(NEXT_NAME))?;
    if !has_any_key && fs::metadata(&config.pile).is_ok_and(|meta| meta.len() > 0) {
        return Err(
            "existing pile has no signing key; refusing to generate a replacement identity".into(),
        );
    }
    ensure_pile(&config.pile, true)?;
    if !has_any_key {
        signing_key_file::init(&config.key)
            .map_err(|e| format!("cannot initialize signing identity: {e}"))?;
    }
    let content = crate::node_keys::content_key(&config.key)
        .map_err(|e| format!("cannot load signing identity: {e:#}"))?;
    signing_key_file::load_existing(&content)
        .map_err(|e| format!("cannot load signing identity: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_are_private_stable_and_named_paths_are_never_created() {
        let d = tempfile::tempdir().unwrap();
        let r = Bootstrap::new(d.path());
        let first = prepare(&r).unwrap();
        assert_eq!(first.to_bytes(), prepare(&r).unwrap().to_bytes());
        let named = d.path().join("missing.pile");
        assert!(ensure_pile(&named, false).is_err());
        assert!(!named.exists());
    }
    #[test]
    fn default_pile_never_follows_a_link() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("target");
        let path = d.path().join("self.pile");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(ensure_pile(&path, true).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn existing_data_never_gets_a_replacement_key() {
        let d = tempfile::tempdir().unwrap();
        let bootstrap = Bootstrap::new(d.path());
        fs::write(&bootstrap.pile, b"retained existing data").unwrap();
        assert!(prepare(&bootstrap).is_err());
        assert!(!bootstrap.key.exists());
        assert_eq!(
            fs::read(&bootstrap.pile).unwrap(),
            b"retained existing data"
        );
    }

    #[test]
    fn interrupted_switch_state_3_never_generates_a_replacement_key() {
        use triblespace::core::signing::SCHEME_ML_DSA_44;
        use triblespace::core::signing_key_file::switch::{NEXT_NAME, RETIRED_NAME};
        let d = tempfile::tempdir().unwrap();
        let bootstrap = Bootstrap::new(d.path());
        let original = prepare(&bootstrap).unwrap();
        let retained = bootstrap.key.with_file_name(RETIRED_NAME);
        let next = bootstrap.key.with_file_name(NEXT_NAME);
        fs::rename(&bootstrap.key, &retained).unwrap();
        signing_key_file::init_typed(&next, SCHEME_ML_DSA_44).unwrap();
        let loaded = prepare(&bootstrap).unwrap();
        assert_eq!(loaded.to_bytes(), original.to_bytes());
        assert!(!bootstrap.key.exists());
    }

    #[test]
    fn key_inspection_error_is_propagated_not_treated_as_absent() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        let bootstrap = Bootstrap {
            pile: d.path().join("self.pile"),
            key: file.join("self.key"),
        };
        let err = prepare(&bootstrap).unwrap_err();
        assert!(err.contains("cannot inspect"), "{err}");
        assert!(!bootstrap.pile.exists());
    }
}
