use super::*;
use triblespace::core::signing_key_file;
use ed25519_dalek::SigningKey;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::StorageFlush;

#[test]
fn erp_role_extends_the_workspace_role_table() {
    let public = faculties::collection_names::table();
    let supported = roles();
    assert_eq!(&supported[..public.len()], &public);
    assert_eq!(supported.len(), public.len() + 3);
    let erp = faculties_erp::bookkeeping::DEFAULT_SCOPE_ID;
    let faculty = crate::loaded_faculty::FACULTY_SCOPE_ID;
    let faculty_selection = crate::loaded_faculty::FACULTY_SELECTION_SCOPE_ID;
    assert!(!public.iter().any(|(role, name)| *role == erp || *name == "erp"));
    assert_eq!(
        &supported[public.len()..],
        &[
            (erp, "erp"),
            (faculty, "faculty"),
            (faculty_selection, "faculty-selection"),
        ]
    );
    assert_eq!(role_name(erp), Some("erp"));
    assert_eq!(role_name(faculty), Some("faculty"));
    assert_eq!(role_name(faculty_selection), Some("faculty-selection"));
    for (role, name) in public {
        assert_eq!(role_name(role), Some(name));
    }
    assert_eq!(role_name(genid().id), None);
}

#[test]
fn saved_empty_bundle_roots_are_discoverable_in_another_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let bootstrap = crate::config::Bootstrap::new(dir.path());
    let signer = crate::init::prepare(&bootstrap).unwrap();
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key,
        signer: signer.verifying_key().to_bytes(),
    };
    let mut node = crate::node_store::NodeStore::open(&bootstrap.pile, signer).unwrap();
    let expected = node.config().unwrap();
    let revision = node.create_workspace(&expected, "Empty bundle").unwrap();
    let routes = node
        .config()
        .unwrap()
        .workspace(revision)
        .unwrap()
        .unwrap()
        .routes;
    let before = std::fs::read(&bootstrap.pile).unwrap();
    let discovery = Discovery::open(&binding).unwrap();
    let (roots, unavailable) = discovery.roots().unwrap();
    assert!(unavailable.is_empty());
    for handle in routes.values() {
        assert!(
            roots
                .iter()
                .any(|root| root.handle == *handle && root.read && root.write)
        );
    }
    assert_eq!(std::fs::read(&bootstrap.pile).unwrap(), before);
    drop(discovery);
    node.close().unwrap();
}

#[test]
fn pending_enrollment_adds_bootstrap_without_replacing_legacy_readable_roots() {
    use triblespace::core::repo::SnapshotSource;
    let dir = tempfile::tempdir().unwrap();
    let bootstrap = crate::config::Bootstrap::new(dir.path());
    let signer = crate::init::prepare(&bootstrap).unwrap();
    let mut node = crate::node_store::NodeStore::open(&bootstrap.pile, signer.clone()).unwrap();
    let legacy = node.pile.collection("unmapped readable graph", faculties::collection_names::private_policy(signer.verifying_key())).unwrap();
    node.pile.commit(legacy, &signer, entity! { metadata::name: "legacy data" }).unwrap();
    let stranger = SigningKey::from_bytes(&[74; 32]);
    let pending = node.pile.collection("known pending root", faculties::collection_names::private_policy(stranger.verifying_key())).unwrap();
    let mut workspace = Workspace::new("Local consent");
    workspace.routes.insert(roles()[0].0, pending.handle());
    let view = node.config().unwrap();
    let revision = node.put_workspace(&view, &workspace).unwrap();
    let seeds = node.workspace_roots().unwrap();
    let before = AllAccessible::discover(&node.pile.snapshot().unwrap(), signer.verifying_key(), seeds).unwrap();
    assert!(before.sync.contains(&legacy.handle()), "legacy unmapped READ behavior is preserved");
    assert!(!before.sync.contains(&pending.handle()));
    assert!(!before.maintenance.contains(&pending.handle()));
    assert_eq!(node.enrolled_roots().unwrap(), [pending.handle()], "current Config selects pending bootstrap without manufacturing authority");
    let view = node.config().unwrap();
    node.remove_workspace_revision(&view, revision).unwrap();
    assert!(node.enrolled_roots().unwrap().is_empty());
    let seeds = node.workspace_roots().unwrap();
    assert!(AllAccessible::discover(&node.pile.snapshot().unwrap(), signer.verifying_key(), seeds).unwrap().sync.contains(&legacy.handle()));
    node.close().unwrap();
}

#[test]
fn local_discovery_preserves_bytes_distinguishes_same_names_and_supports_exact_probe() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.pile");
    let key = dir.path().join("data.key");
    std::fs::File::create(&path).unwrap();
    let signer = signing_key_file::init(&key).unwrap();
    let stranger = SigningKey::from_bytes(&[84; 32]);
    let mut pile = faculties::storage::open_pile_strict_as(&path, signer.verifying_key()).unwrap();
    let own = pile
        .collection(
            "wiki",
            faculties::collection_names::private_policy(signer.verifying_key()),
        )
        .unwrap();
    let read_only = pile
        .collection(
            "wiki",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(stranger.verifying_key()),
            ),
        )
        .unwrap();
    let denied = pile
        .collection(
            "wiki",
            faculties::collection_names::private_policy(stranger.verifying_key()),
        )
        .unwrap();
    let descriptor_only = pile
        .collection(
            "files",
            faculties::collection_names::private_policy(signer.verifying_key()),
        )
        .unwrap();
    for (root, author) in [(own, &signer), (read_only, &stranger), (denied, &stranger)] {
        pile.commit(root, author, entity! { metadata::name: "fixture" })
            .unwrap();
    }
    pile.flush().unwrap();
    pile.close().unwrap();
    let before = std::fs::read(&path).unwrap();
    let key_before = std::fs::read(&key).unwrap();
    let binding = NodeBinding {
        pile: path.clone(),
        key: key.clone(),
        signer: signer.verifying_key().to_bytes(),
    };
    let discovery = Discovery::open(&binding).unwrap();
    let (roots, unavailable) = discovery.roots().unwrap();
    assert!(unavailable.is_empty(), "{unavailable:?}");
    assert_eq!(roots.len(), 3);
    assert!(roots.iter().all(|root| root.name == "wiki"));
    assert!(
        roots
            .iter()
            .any(|root| root.handle == own.handle() && root.read && root.write)
    );
    assert!(
        roots
            .iter()
            .any(|root| root.handle == read_only.handle() && root.read && !root.write)
    );
    assert!(
        roots
            .iter()
            .any(|root| root.handle == denied.handle() && !root.read && !root.write)
    );
    assert_eq!(
        discovery.probe(descriptor_only.handle()).unwrap().name,
        "files"
    );
    let wiki = faculties::schemas::wiki::DEFAULT_SCOPE_ID;
    assert_eq!(
        discovery.select(wiki, own.handle()).unwrap().handle,
        own.handle()
    );
    assert_eq!(
        discovery.select(wiki, read_only.handle()).unwrap().handle,
        read_only.handle()
    );
    assert!(discovery.select(wiki, denied.handle()).is_err());
    assert!(discovery.select(wiki, descriptor_only.handle()).is_ok());
    let erp = faculties_erp::bookkeeping::DEFAULT_SCOPE_ID;
    assert!(discovery.select(erp, own.handle()).is_ok());
    assert!(discovery.select(erp, read_only.handle()).is_ok());
    assert!(discovery.select(erp, denied.handle()).is_err());
    let custom_role = genid().id;
    assert!(discovery.select(custom_role, own.handle()).is_ok());
    assert!(discovery.select(custom_role, denied.handle()).is_err());
    assert!(roles().iter().any(|(id, name)| {
        *id == crate::loaded_faculty::FACULTY_SCOPE_ID && *name == "faculty"
    }));
    assert!(roles().iter().any(|(id, name)| {
        *id == crate::loaded_faculty::FACULTY_SELECTION_SCOPE_ID && *name == "faculty-selection"
    }));
    assert!(
        discovery
            .select(wiki, CollectionHandle::new([95; 32]))
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read(&key).unwrap(), key_before);
}

#[test]
fn all_accessible_uses_actual_read_and_revisits_new_record_and_proof_resources() {
    use triblespace::core::collection::{CollectionRead, grant_collection_read};
    use triblespace::core::repo::SnapshotSource;
    let host = SigningKey::from_bytes(&[11; 32]);
    let owner = SigningKey::from_bytes(&[12; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let first = store
        .collection(
            "root",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    let invited = store
        .collection(
            "invitation only",
            faculties::collection_names::private_policy(owner.verifying_key()),
        )
        .unwrap();
    let denied = store
        .collection(
            "denied",
            faculties::collection_names::private_policy(owner.verifying_key()),
        )
        .unwrap();
    store
        .commit(first, &host, entity! {metadata::name:"first"})
        .unwrap();
    store
        .commit(denied, &owner, entity! {metadata::name:"denied"})
        .unwrap();
    let old = store.snapshot().unwrap();
    let before = AllAccessible::discover(&old, host.verifying_key(), []).unwrap();
    assert_eq!(before.sync, vec![first.handle()]);
    assert_eq!(before.denied, vec![denied.handle()]);
    grant_collection_read(&mut store, invited.handle(), &owner, host.verifying_key()).unwrap();
    let next = store.snapshot().unwrap();
    assert!(
        !next.collections().unwrap().contains(&invited.handle()),
        "proof resource has no collection record"
    );
    let after = AllAccessible::discover(&next, host.verifying_key(), []).unwrap();
    assert!(after.sync.contains(&invited.handle()));
    assert!(
        !AllAccessible::discover(&old, host.verifying_key(), [])
            .unwrap()
            .sync
            .contains(&invited.handle())
    );
    let later = store
        .collection(
            "later",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    store
        .commit(later, &host, entity! {metadata::name:"later"})
        .unwrap();
    assert!(
        AllAccessible::discover(&store.snapshot().unwrap(), host.verifying_key(), [])
            .unwrap()
            .sync
            .contains(&later.handle())
    );
}

#[test]
fn passive_non_descriptors_are_inert_but_explicit_roots_still_warn() {
    use triblespace::core::capability::{CapabilityHandle, CapabilityProof, CapabilityResource};
    use triblespace::core::collection::{CollectionCommit, CollectionStore, empty_metadata_handle};
    use triblespace::core::repo::{BlobStorePut, CapabilityProofStore, SnapshotSource};
    use triblespace::prelude::blobencodings::SimpleArchive;

    let host = SigningKey::from_bytes(&[19; 32]);
    let owner = SigningKey::from_bytes(&[20; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let resource = store
        .put::<SimpleArchive, _>(entity! { metadata::tag: metadata::KIND_MULTI }.facts().clone())
        .unwrap();
    store
        .insert_proof(CapabilityProof::new(
            CapabilityResource::from(resource),
            &owner,
            CapabilityHandle::new([24; 32]),
            host.verifying_key(),
        ))
        .unwrap();
    let legacy = store.put::<SimpleArchive, _>(TribleSet::new()).unwrap();
    store
        .insert(CollectionRecord::Commit(CollectionCommit::sign(
            &owner,
            legacy,
            resource.into(),
            empty_metadata_handle(),
        )))
        .unwrap();

    let snapshot = store.snapshot().unwrap();
    let mut roots = [resource, legacy];
    roots.sort_unstable();
    assert_eq!(candidates(&snapshot, []).unwrap(), roots);
    let passive = AllAccessible::discover(&snapshot, host.verifying_key(), []).unwrap();
    assert_eq!(passive, AllAccessible::default());
    for root in roots {
        let explicit = AllAccessible::discover(&snapshot, host.verifying_key(), [root]).unwrap();
        assert_eq!(
            explicit.pending,
            [format!(
                "blake3:{}: collection record is missing metadata::tag",
                hex::encode(root.raw)
            )]
        );
    }
}

#[test]
fn invitation_without_descriptor_or_definition_is_pending_not_permission() {
    use triblespace::core::capability::{CapabilityHandle, CapabilityProof, CapabilityResource};
    use triblespace::core::collection::KIND_COLLECTION_DESCRIPTOR;
    use triblespace::core::repo::{BlobStorePut, CapabilityProofStore, SnapshotSource};
    let host = SigningKey::from_bytes(&[21; 32]);
    let owner = SigningKey::from_bytes(&[22; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let absent = CollectionHandle::new([23; 32]);
    let descriptor = store
        .collection(
            "incomplete proof",
            faculties::collection_names::private_policy(owner.verifying_key()),
        )
        .unwrap();
    let ambiguous = entity! { metadata::tag: KIND_COLLECTION_DESCRIPTOR }
        + entity! { metadata::tag: KIND_COLLECTION_DESCRIPTOR, metadata::name: "second" };
    let malformed = store
        .put::<blobencodings::SimpleArchive, _>(ambiguous.facts().clone())
        .unwrap();
    let cases = [
        (absent, "descriptor unavailable"),
        (descriptor.handle(), "invitation capability metadata pending"),
        (malformed, "collection record contains repeated metadata::tag"),
    ];
    for (root, _) in cases {
        store
            .insert_proof(CapabilityProof::new(
                CapabilityResource::from(root),
                &owner,
                CapabilityHandle::new([24; 32]),
                host.verifying_key(),
            ))
            .unwrap();
    }
    let selection =
        AllAccessible::discover(&store.snapshot().unwrap(), host.verifying_key(), []).unwrap();
    assert!(selection.sync.is_empty());
    assert!(selection.denied.is_empty());
    assert_eq!(selection.pending.len(), cases.len());
    for (root, reason) in cases {
        let prefix = format!("blake3:{}: {reason}", hex::encode(root.raw));
        assert!(selection.pending.iter().any(|line| line.starts_with(&prefix)));
    }
}

#[test]
fn local_attachments_follow_readable_parent_without_policy_or_write_gate() {
    use triblespace::core::repo::SnapshotSource;
    let host = SigningKey::from_bytes(&[31; 32]);
    let owner = SigningKey::from_bytes(&[32; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let root = store
        .collection(
            "read only root",
            CollectionPolicy::new(
                AdmissionPolicy::Open,
                AdmissionPolicy::direct(owner.verifying_key()),
            ),
        )
        .unwrap();
    store
        .commit(root, &owner, entity! {metadata::name:"row"})
        .unwrap();
    let attached = store.attach(root, simple_to_succinct()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime
        .block_on(store.maintain_attached(attached, &host))
        .unwrap();
    let mut selection =
        AllAccessible::discover(&store.snapshot().unwrap(), host.verifying_key(), []).unwrap();
    crate::runtime::register_workspace_targets(&mut store, host.verifying_key(), &mut selection,
        [(faculties::schemas::message::DEFAULT_SCOPE_ID, root.handle())]).unwrap();
    assert_eq!(selection.sync, vec![root.handle()]);
    assert!(!selection.maintenance.contains(&root.handle()));
    assert!(selection.maintenance.contains(&attached.handle()));
}

#[test]
fn derived_roots_are_read_selected_and_unknown_mapping_does_not_stop_supported_dependencies() {
    use trible::maintenance::{Driver, Event, SuccinctBackend, Target};
    use triblespace::core::capability::policy;
    use triblespace::core::collection::{CollectionSnapshotExt, records};
    use triblespace::core::metadata::MetaDescribe;
    use triblespace::core::repo::BlobStorePut;
    let host = SigningKey::from_bytes(&[41; 32]);
    let mut store = MemoryRepo::for_host(host.verifying_key());
    let root = store
        .collection(
            "parent",
            faculties::collection_names::private_policy(host.verifying_key()),
        )
        .unwrap();
    store
        .commit(root, &host, entity! {metadata::name:"row"})
        .unwrap();
    let attachment = store.attach(root, simple_to_succinct()).unwrap();
    // A descriptor with an explicitly unsupported mapping is still an
    // authorized derived collection, not an attachment or false denial.
    let descriptor = entity! {
        metadata::tag: records::KIND_COLLECTION_DESCRIPTOR,
        records::collection_source: root.handle(),
        policy::resource_policy*: faculties::collection_names::private_policy(host.verifying_key()).fragment(),
        records::collection_representation*: <blobencodings::SimpleArchive as MetaDescribe>::describe(),
        records::collection_mapping*: entity!{ records::mapping_algorithm: genid().id },
    };
    let derived = store
        .put::<blobencodings::SimpleArchive, _>(descriptor.facts().clone())
        .unwrap();
    let selection = AllAccessible::discover(
        &store.snapshot().unwrap(),
        host.verifying_key(),
        [derived, attachment.handle()],
    )
    .unwrap();
    assert!(
        selection.sync.contains(&derived),
        "derived is not excluded as a host-local attachment"
    );
    assert!(!selection.sync.contains(&attachment.handle()));
    let mut driver = Driver::new(
        [Target::Handle(derived), Target::Handle(attachment.handle())],
        true,
        SuccinctBackend::Cpu,
    )
    .unwrap();
    let mut order = Vec::new();
    let mut errors = Vec::new();
    let mut observer = |event| match event {
        Event::HopStarted { collection } => order.push(collection),
        Event::HopFinished {
            error: Some(error), ..
        }
        | Event::Failure { error, .. } => errors.push(error),
        _ => {}
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pass = runtime
        .block_on(driver.tick(&mut store, &host, &mut observer))
        .unwrap()
        .unwrap();
    assert_eq!(pass.failures, 1);
    assert!(!errors.is_empty(), "unsupported mapping remains visible");
    assert_eq!(
        order.first(),
        Some(&root.handle()),
        "upstream before derived or attached target"
    );
    assert_eq!(
        order
            .iter()
            .filter(|handle| **handle == root.handle())
            .count(),
        1
    );
    assert_eq!(
        store
            .snapshot()
            .unwrap()
            .attached(attachment)
            .unwrap()
            .cover()
            .len(),
        1,
        "supported attachment still advances"
    );
}

#[test]
fn switched_discovery_surfaces_keyed_commit_proof_and_derive_only_targets_without_leaking_private_derived() {
    use triblespace::core::blob::Blob;
    use triblespace::core::capability::{capability_action, keyed::KeyedCapabilityProof};
    use triblespace::core::collection::{
        ACTION_READ, ACTION_WRITE, DeriveMapping, KeyedCommit, KeyedDerive, KeyedFoundation,
        SourceLocator, descriptor, read_capability, successor::quorum_binding,
    };
    use triblespace::core::repo::{
        BlobStorePut, KeyedAttachStore, KeyedCommitStore, KeyedProofStore, SnapshotSource,
    };
    use triblespace::core::signing::{Signer, SigningPublicKey, SigningSignature};

    struct GenericDerive;
    impl DeriveMapping for GenericDerive {
        type Source = blobencodings::SimpleArchive;
        type Target = blobencodings::SimpleArchive;
        fn fragment(&self) -> Fragment {
            entity! {
                metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_MAPPING,
                triblespace::core::collection::records::mapping_algorithm: Id::new([0xA1; 16]).unwrap(),
            }
        }
        fn bind(
            _: &Fragment,
            _: &Fragment,
        ) -> Result<Self, triblespace::core::collection::CollectionOperationError> {
            Ok(Self)
        }
        fn map<R: StoreRead>(
            &self,
            source: &Blob<blobencodings::SimpleArchive>,
            _reader: &R,
        ) -> Result<Blob<blobencodings::SimpleArchive>, triblespace::core::collection::CollectionOperationError> {
            Ok(source.clone())
        }
    }

    struct ModelDerive {
        model_collection: CollectionHandle,
        model_root: Id,
        kernel_profile: Id,
    }
    impl DeriveMapping for ModelDerive {
        type Source = blobencodings::SimpleArchive;
        type Target = blobencodings::SimpleArchive;
        fn fragment(&self) -> Fragment {
            entity! {
                metadata::tag: triblespace::core::collection::records::KIND_COLLECTION_MAPPING,
                triblespace::core::collection::records::mapping_algorithm: Id::new([0xA2; 16]).unwrap(),
                derived_model_attrs::model_collection: self.model_collection,
                derived_model_attrs::model_root: self.model_root,
                derived_model_attrs::wemm_kernel_profile: self.kernel_profile,
            }
        }
        fn bind(
            _: &Fragment,
            _: &Fragment,
        ) -> Result<Self, triblespace::core::collection::CollectionOperationError> {
            unreachable!()
        }
        fn map<R: StoreRead>(
            &self,
            source: &Blob<blobencodings::SimpleArchive>,
            _reader: &R,
        ) -> Result<Blob<blobencodings::SimpleArchive>, triblespace::core::collection::CollectionOperationError> {
            Ok(source.clone())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let bootstrap = crate::config::Bootstrap::new(dir.path());
    let legacy = crate::init::prepare(&bootstrap).unwrap();
    crate::node_keys::switched_fixture(&bootstrap.key);
    let mut node = crate::node_store::NodeStore::open_node(&bootstrap.pile, &bootstrap.key).unwrap();
    let typed_signer = match &node.writer {
        crate::node_keys::NodeWriter::Keyed(keyed) => keyed.signer().clone(),
        _ => panic!("expected switched keyed writer"),
    };
    let stranger = Signer::ml_dsa_44_from_seed(&[0xC3; 32]).unwrap();

    let own_rw = quorum_binding(
        entity! { capability_action: ACTION_READ },
        [typed_signer.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(
            entity! { capability_action: ACTION_WRITE },
            [typed_signer.public_key()],
            1,
        )
        .unwrap();
    let stranger_rw = quorum_binding(
        entity! { capability_action: ACTION_READ },
        [stranger.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(
            entity! { capability_action: ACTION_WRITE },
            [stranger.public_key()],
            1,
        )
        .unwrap();

    // 1. KeyedCommit-only root (not in any workspace route, no legacy records).
    let keyed_root = node
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            descriptor::named_with_policies::<blobencodings::SimpleArchive>(
                "keyed-unrouted-root",
                own_rw.clone(),
            ),
        )
        .unwrap();
    let commit_data = node
        .pile
        .put::<blobencodings::SimpleArchive, _>(entity! { metadata::name: "pq" }.facts().clone())
        .unwrap();
    let commit_meta = node
        .pile
        .put::<blobencodings::SimpleArchive, _>(TribleSet::new())
        .unwrap();
    let (commit_claim, commit_pk, commit_sig) = KeyedCommit::sign(
        &typed_signer,
        keyed_root.handle(),
        commit_data.into(),
        commit_meta.into(),
    )
    .unwrap();
    node.pile.put::<SigningPublicKey, _>(commit_pk).unwrap();
    node.pile.put::<SigningSignature, _>(commit_sig).unwrap();
    node.pile.insert_keyed_commit(&commit_claim).unwrap();

    // 2. KeyedProof-only root (zero records, only a keyed READ grant from stranger).
    let proof_root = node
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            descriptor::named_with_policies::<blobencodings::SimpleArchive>(
                "keyed-proof-only-root",
                stranger_rw.clone(),
            ),
        )
        .unwrap();
    let own_pk_handle = node
        .pile
        .put::<SigningPublicKey, _>(typed_signer.public_key())
        .unwrap();
    node.pile
        .put::<SigningPublicKey, _>(stranger.public_key())
        .unwrap();
    let (root_grant, root_grant_sig) = KeyedCapabilityProof::new(
        proof_root.handle().into(),
        &stranger,
        read_capability(),
        own_pk_handle,
    )
    .unwrap();
    node.pile.put::<SigningSignature, _>(root_grant_sig).unwrap();
    node.pile.insert_keyed_proof(&root_grant).unwrap();

    // 3. DERIVE-only target with model metadata (zero COMMITs, zero extra/routes).
    let model_col = CollectionHandle::new([0x51; 32]);
    let model_root_id = Id::new([0x52; 16]).unwrap();
    let kernel_profile_id = Id::new([0x53; 16]).unwrap();
    let model_derived = node
        .pile
        .derive_with(
            keyed_root,
            ModelDerive {
                model_collection: model_col,
                model_root: model_root_id,
                kernel_profile: kernel_profile_id,
            },
            own_rw.clone(),
        )
        .unwrap();
    let derived_out = node
        .pile
        .put::<blobencodings::SimpleArchive, _>(entity! { metadata::name: "row" }.facts().clone())
        .unwrap();
    let (derive_claim, derive_pk, derive_sig) = KeyedDerive::sign(
        &typed_signer,
        model_derived.handle(),
        SourceLocator::of([0x61; 32]),
        derived_out.into(),
    )
    .unwrap();
    node.pile.put::<SigningPublicKey, _>(derive_pk).unwrap();
    node.pile.put::<SigningSignature, _>(derive_sig).unwrap();
    node.pile
        .insert_keyed_foundation(&KeyedFoundation::Derive(derive_claim))
        .unwrap();

    // 4. Proof-only derived target (no model metadata, zero records, READ grant only).
    let proof_derived = node
        .pile
        .derive_with(keyed_root, GenericDerive, stranger_rw.clone())
        .unwrap();
    let (derived_grant, derived_grant_sig) = KeyedCapabilityProof::new(
        proof_derived.handle().into(),
        &stranger,
        read_capability(),
        own_pk_handle,
    )
    .unwrap();
    node.pile
        .put::<SigningSignature, _>(derived_grant_sig)
        .unwrap();
    node.pile.insert_keyed_proof(&derived_grant).unwrap();

    // 5. Unauthorized private derived target WITH a KeyedDerive record (stranger only).
    let private_source = node
        .pile
        .register_collection::<blobencodings::SimpleArchive>(
            descriptor::named_with_policies::<blobencodings::SimpleArchive>(
                "stranger-private-src",
                stranger_rw.clone(),
            ),
        )
        .unwrap();
    let private_derived = node
        .pile
        .derive_with(
            private_source,
            ModelDerive {
                model_collection: CollectionHandle::new([0x99; 32]),
                model_root: Id::new([0x98; 16]).unwrap(),
                kernel_profile: Id::new([0x97; 16]).unwrap(),
            },
            stranger_rw,
        )
        .unwrap();
    let (priv_claim, priv_pk, priv_sig) = KeyedDerive::sign(
        &stranger,
        private_derived.handle(),
        SourceLocator::of([0x62; 32]),
        derived_out.into(),
    )
    .unwrap();
    node.pile.put::<SigningPublicKey, _>(priv_pk).unwrap();
    node.pile.put::<SigningSignature, _>(priv_sig).unwrap();
    node.pile
        .insert_keyed_foundation(&KeyedFoundation::Derive(priv_claim))
        .unwrap();

    // 6. Local attached index on keyed_root.
    let attached = node
        .pile
        .attach(keyed_root, simple_to_succinct())
        .unwrap();
    node.pile
        .attach_keyed(
            &typed_signer,
            attached.handle(),
            triblespace::core::inline::Inline::new([0x71; 32]),
            triblespace::core::inline::Inline::new([0x72; 32]),
        )
        .unwrap();

    node.pile.flush().unwrap();
    node.close().unwrap();

    let before = std::fs::read(&bootstrap.pile).unwrap();
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: legacy.verifying_key().to_bytes(),
    };
    let discovery = Discovery::open(&binding).unwrap();
    let inv = discovery.inventory().unwrap();
    assert_eq!(
        std::fs::read(&bootstrap.pile).unwrap(),
        before,
        "inventory must never write"
    );

    // Both unrouted KeyedCommit root and KeyedProof-only root are discovered.
    assert!(
        inv.roots
            .iter()
            .any(|r| r.handle == keyed_root.handle() && r.read && r.write),
        "KeyedCommit-only root missing: {:?}",
        inv.roots
    );
    assert!(
        inv.roots
            .iter()
            .any(|r| r.handle == proof_root.handle() && r.read && !r.write),
        "KeyedProof-only root missing: {:?}",
        inv.roots
    );

    // DERIVE-only target with model metadata appears as record-backed with 1 keyed derive claim.
    let md = inv
        .derived
        .iter()
        .find(|d| d.handle == model_derived.handle())
        .expect("DERIVE-only target missing from inventory");
    assert_eq!(md.source, keyed_root.handle());
    assert_eq!(md.backing, DiscoveryBacking::RecordBacked);
    assert_eq!(md.record_claims.keyed_derives, 1);
    assert_eq!(md.record_claims.legacy_derives, 0);
    assert_eq!(md.record_claims.total(), 1);
    assert_eq!(md.mapping_algorithm, Some(Id::new([0xA2; 16]).unwrap()));
    assert_eq!(md.model.collection, Some(model_col));
    assert_eq!(md.model.root, Some(model_root_id));
    assert_eq!(md.model.kernel_profile, Some(kernel_profile_id));
    assert!(md.read && md.write);

    // Proof-only derived target appears as proof-only with 0 record claims and empty model info.
    let pd = inv
        .derived
        .iter()
        .find(|d| d.handle == proof_derived.handle())
        .expect("proof-only derived target missing from inventory");
    assert_eq!(pd.source, keyed_root.handle());
    assert_eq!(pd.backing, DiscoveryBacking::ProofOnly);
    assert_eq!(pd.record_claims.total(), 0);
    assert!(pd.model.is_empty());
    assert!(pd.read && !pd.write);

    // Unauthorized private derived target MUST NOT appear in `derived`.
    assert!(
        !inv.derived
            .iter()
            .any(|d| d.handle == private_derived.handle()),
        "unauthorized derived target leaked into derived list"
    );
    assert_eq!(inv.unavailable_breakdown.derived_admitted, 2);
    assert_eq!(inv.unavailable_breakdown.attached, 1);
    assert!(inv.unavailable_breakdown.other >= 1);
    assert_eq!(
        inv.unavailable_breakdown.derived_admitted
            + inv.unavailable_breakdown.attached
            + inv.unavailable_breakdown.missing_descriptor
            + inv.unavailable_breakdown.other,
        inv.unavailable.len()
    );

    // AllAccessible::discover (with empty extra) also discovers KeyedCommit, KeyedProof, and DERIVE-only targets.
    let mut reopened = crate::node_store::NodeStore::open_node(&bootstrap.pile, &bootstrap.key).unwrap();
    let accessible = AllAccessible::discover(
        &reopened.pile.snapshot().unwrap(),
        reopened.writer.id(),
        [],
    )
    .unwrap();
    assert!(accessible.sync.contains(&keyed_root.handle()));
    assert!(accessible.sync.contains(&proof_root.handle()));
    assert!(accessible.sync.contains(&model_derived.handle()));
    assert!(accessible.sync.contains(&proof_derived.handle()));
    assert!(accessible.denied.contains(&private_derived.handle()));
    reopened.close().unwrap();
}
