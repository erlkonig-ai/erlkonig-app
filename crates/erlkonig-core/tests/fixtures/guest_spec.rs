use super::{FacultyExportSpec, RustBuildSpec, RustDepKit, RustSourceFile};
use faculties::storage::Storage;
use std::path::PathBuf;
use std::sync::OnceLock;
use triblespace::core::repo::{BlobStorePut, StorageFlush};

pub fn kit() -> &'static RustDepKit {
    static KIT: OnceLock<RustDepKit> = OnceLock::new();
    KIT.get_or_init(|| {
        let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
        let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
            .map_or_else(|| guests.join("target"), PathBuf::from)
            .join("goals-kit");
        RustDepKit::from_cargo_build(
            &guests,
            "erlkonig-goals-guest",
            &["anybytes", "anyhow", "erlkonig_guest", "triblespace"],
            &target,
        )
        .unwrap()
    })
}

pub fn goals() -> String {
    include_str!("../../../../guests/goals/src/lib.rs")
        .lines()
        .filter(|line| !line.starts_with("#[path = "))
        .map(|line| format!("{line}\n"))
        .collect()
}

pub fn spec(storage: &Storage, source: &str, symbol: &str, goals: bool) -> RustBuildSpec<'static> {
    let mut files = vec![("lib.rs", source)];
    if goals {
        files.push((
            "compass.rs",
            include_str!("../../../../../faculties/src/schemas/compass.rs"),
        ));
        files.push((
            "read.rs",
            include_str!("../../../../../faculties/src/goals/read.rs"),
        ));
    }
    let files = storage
        .with_store(|store, _, _| {
            let mut stored = Vec::new();
            for (path, text) in files {
                stored.push(RustSourceFile {
                    path,
                    blob_handle: store
                        .put(text.to_owned())
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?,
                });
            }
            store.flush().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            Ok(stored)
        })
        .unwrap();
    RustBuildSpec {
        crate_root: "lib.rs",
        files,
        exports: vec![FacultyExportSpec::host_bytes(symbol)],
        kit: Some(kit()),
    }
}
