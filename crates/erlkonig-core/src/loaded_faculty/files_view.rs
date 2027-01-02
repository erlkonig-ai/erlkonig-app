//! Optional Files card on the selected imports reader. Only the viewer opens a row.
use super::host_abi::*;
use super::*;
use faculties::schemas::files::{
    DEFAULT_SCOPE_ID as FILES, KIND_DIRECTORY, KIND_FILE, KIND_IMPORT, file,
};
use faculties::storage::stored_canonical_facts_complete;
use triblespace::core::repo::StoreRead;

// First u32 of trible genid 3DC7D014EA89CAE59939B85B0F2332E4.
const OP_VIEW_FILE: u32 = 0x3DC7_D014;
const READER: &str = "files_imports";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilesView {
    pub selection_id: Id,
    pub revision_id: Id,
    pub rows: Vec<FilesViewRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilesViewRow {
    pub import: Id,
    pub root: Id,
    pub label: String,
}

/// Worker only. The caller supplies the workspace storage, Files facts and snapshot
/// of the observation to which it will bind OPEN, after releasing the node lock.
/// A stale or incomplete selection is an error for this card only.
pub fn files_view<R: StoreRead + Clone>(
    runtime: &dyn LoadedFacultyRuntime,
    workspace_id: Id,
    storage: &Storage,
    facts: &FactArchive,
    snapshot: &R,
) -> Result<Option<FilesView>> {
    let Some(routes) = storage.collection_routes() else {
        return Ok(None);
    };
    let (Some(&defs), Some(&sels), Some(&files)) = (
        routes.get(&FACULTY_SCOPE_ID),
        routes.get(&FACULTY_SELECTION_SCOPE_ID),
        routes.get(&FILES),
    ) else {
        return Ok(None);
    };
    storage.validate_workspace_in(snapshot)?;
    if storage
        .selected_workspace()
        .is_some_and(|ws| ws.id != workspace_id)
    {
        bail!("Files view workspace mismatch");
    }
    // Check route admission first. Even absence must be observed through the
    // viewer's tracked snapshot so an arriving selection can refresh the card.
    let live = active_workspace_tools(storage)?.remove(READER);
    // The catalog is live. Check the same head, grants and definition on the
    // displayed snapshot, including a rollback to identical executable bytes.
    let definitions = stored_canonical_facts_complete(snapshot, Collection::open(snapshot, defs)?)?;
    let selections = if sels == defs {
        definitions.clone()
    } else {
        stored_canonical_facts_complete(snapshot, Collection::open(snapshot, sels)?)?
    };
    let observed =
        resolve_selections(snapshot, defs, definitions, sels, selections)?.remove(READER);
    if observed != live {
        bail!("Files reader changed since this observation");
    }
    let Some(revision) = observed else {
        return Ok(None);
    };
    let pin = revision
        .pinned_selection
        .as_ref()
        .context("missing Files selection")?;
    if !revision.write_roles.is_empty() || !revision.required_roles.contains(&FILES) {
        bail!("Files view requires a read-only Files reader");
    }
    let host = prepare_scoped_host_with_access(workspace_id, storage, &revision, false)?;
    let handler = runtime.load(&revision, storage)?;
    if handler.revision_id() != revision.revision_id {
        bail!("loaded Files reader revision mismatch");
    }
    // Never let an accidentally mismatched caller archive supply guest data.
    let routed = stored_canonical_facts_view(snapshot, Collection::open(snapshot, files)?)?;
    let request = FilesViewRequest {
        workspace_id: host.workspace_id(),
        facts: &routed,
        read: &|raw| {
            let handle = Inline::<inlineencodings::Handle<blobencodings::RawBytes>>::new(raw);
            match snapshot.get::<Bytes, _>(handle) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if is_missing_blob(&error) => Ok(None),
                Err(error) => Err(format!("read Files path: {error}")),
            }
        },
    };
    let Some(rows) = handler.files_rows(request)? else {
        return Ok(None);
    };
    for row in &rows {
        if !allowed(facts, row.import, row.root) {
            bail!("Files row unavailable in the displayed observation");
        }
    }
    Ok(Some(FilesView {
        selection_id: pin.selection_id,
        revision_id: revision.revision_id,
        rows,
    }))
}

fn allowed(facts: &FactArchive, import: Id, root: Id) -> bool {
    exists!(and!(
        pattern!(facts, [{ import @ metadata::tag: KIND_IMPORT, file::root: root }]),
        or!(
            pattern!(facts, [{ root @ metadata::tag: KIND_FILE }]),
            pattern!(facts, [{ root @ metadata::tag: KIND_DIRECTORY }]),
        )
    ))
}

/// Constructed only by the workspace resolver. No storage or signer crosses the ABI.
pub struct FilesViewRequest<'a> {
    workspace_id: Id,
    facts: &'a FactArchive,
    read: &'a dyn Fn([u8; 32]) -> Result<Option<Bytes>, String>,
}

impl FilesViewRequest<'_> {
    pub(super) fn invoke(self, loaded: &LoadedFaculty, symbol: &str) -> Result<Vec<FilesViewRow>> {
        self.collect(|callback| Ok(loaded.call_host(symbol, &self.workspace_id[..], callback)?))
    }

    fn collect(
        &self,
        call: impl FnOnce(&mut dyn FnMut(u32, &[u8]) -> Result<Vec<u8>, String>) -> Result<Vec<u8>>,
    ) -> Result<Vec<FilesViewRow>> {
        let mut rows = Vec::new();
        let mut projected = BTreeSet::new();
        let mut failed = false;
        let output = call(&mut |op, req| {
            if failed {
                return Err("Files view already failed".into());
            }
            // Sticky even if a native guest ignores the return code or the
            // outer ABI trampoline catches a panic.
            failed = true;
            let response = match op {
                OP_ARG_KEYS if req.is_empty() => 0u32.to_le_bytes().to_vec(),
                OP_LEAF_PATTERN_ESTIMATE
                | OP_LEAF_PATTERN_PROPOSE
                | OP_LEAF_PATTERN_CONFIRM
                | OP_LEAF_PATTERN_SATISFIED
                    if read_id16(req, 0)? == FILES =>
                {
                    pattern_op(op, req, self.facts, &mut projected)?
                }
                OP_TRY_GET_BLOB => {
                    let raw: [u8; 32] = req.try_into().map_err(|_| "invalid path handle")?;
                    let path =
                        Inline::<inlineencodings::Handle<blobencodings::UTF8String>>::new(raw);
                    if !projected.contains(&raw)
                        || !exists!(pattern!(self.facts, [{
                            _?import @ metadata::tag: KIND_IMPORT, file::source_path: path
                        }]))
                    {
                        return Err("unprojected or unavailable import path".into());
                    }
                    match (self.read)(raw)? {
                        Some(bytes) => [&[1u8][..], bytes.as_ref()].concat(),
                        None => vec![0],
                    }
                }
                OP_VIEW_FILE => {
                    let import = read_id16(req, 0)?;
                    let root = read_id16(req, 16)?;
                    if rows.len() >= 20 || req.len() > 32 + 4096 {
                        return Err("Files view exceeds row or label limit".into());
                    }
                    let label = std::str::from_utf8(&req[32..]).map_err(|_| "invalid label")?;
                    if !allowed(self.facts, import, root) {
                        return Err("unavailable Files import and root".into());
                    }
                    rows.push(FilesViewRow {
                        import,
                        root,
                        label: label.to_owned(),
                    });
                    Vec::new()
                }
                _ => return Err(format!("operation {op} unavailable to Files view")),
            };
            failed = false;
            Ok(response)
        })?;
        if failed || !output.is_empty() {
            bail!("Files view failed a callback or returned unexpected output");
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_success_exposes_files_rows() -> Result<()> {
        let first = entity! { metadata::tag: &KIND_FILE };
        let second = entity! { metadata::tag: &KIND_DIRECTORY };
        let root = first.root().unwrap();
        let other = second.root().unwrap();
        let mut data = entity! { metadata::tag: &KIND_IMPORT, file::root: &root };
        let import = data.root().unwrap();
        data += first;
        data += second;
        data += entity! { metadata::tag: &KIND_IMPORT, file::root: &other };
        let facts = FactArchive::new(vec![data.facts().into()]);
        let request = FilesViewRequest {
            workspace_id: genid().id,
            facts: &facts,
            read: &|_| panic!("no blob projected"),
        };
        let row = |id: Id, label: &[u8]| [&import[..], &id[..], label].concat();
        let good = row(root, &vec![b'a'; 4096]);
        let rows = request.collect(|op| {
            for _ in 0..20 {
                op(OP_VIEW_FILE, &good).unwrap();
            }
            Ok(Vec::new())
        })?;
        assert_eq!(rows.len(), 20);
        assert_eq!(rows[0].root, root);
        assert_eq!(rows[0].import, import);
        assert_eq!(rows[0].label.len(), 4096);

        for (opcode, bad) in [
            (OP_VIEW_FILE, row(other, b"wrong pairing")),
            (OP_VIEW_FILE, row(root, &[0xff])),
            (OP_VIEW_FILE, row(root, &vec![b'a'; 4097])),
            (OP_VIEW_FILE, vec![0; 31]),
            (OP_PUT_BLOB, vec![]),
            (OP_STAGE_INTRINSIC, vec![]),
            (OP_STAGE_ROOTED, vec![]),
            (OP_TRY_GET_BLOB, vec![0; 32]),
            (OP_LEAF_PATTERN_SATISFIED, [&other[..], &[0; 99]].concat()),
        ] {
            let result = request.collect(|op| {
                op(OP_VIEW_FILE, &good).unwrap();
                assert!(op(opcode, &bad).is_err());
                assert!(op(OP_VIEW_FILE, &good).is_err());
                Ok(Vec::new()) // Deliberately ignore both failures.
            });
            assert!(result.is_err());
        }
        assert!(
            request
                .collect(|op| {
                    for _ in 0..21 {
                        let _ = op(OP_VIEW_FILE, &good);
                    }
                    Ok(Vec::new())
                })
                .is_err()
        );
        assert!(
            request
                .collect(|op| {
                    op(OP_VIEW_FILE, &good).unwrap();
                    bail!("late guest failure")
                })
                .is_err()
        );
        assert!(
            request
                .collect(|op| {
                    op(OP_VIEW_FILE, &good).unwrap();
                    Ok(b"not another text output".to_vec())
                })
                .is_err()
        );
        Ok(())
    }
}
