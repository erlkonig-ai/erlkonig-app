//! Write, clock, id, role and typed-argument operations on [`Host`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_int, c_void};

use anybytes::Bytes;
use erlkonig_guest::{Host, Outcome};
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::genid::GenId;
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::trible::{build_intrinsic_entity, Fragment, IntrinsicEntityRow};
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::NsTAIInterval;
use triblespace::prelude::*;

struct WriteHost {
    allowed_roles: BTreeSet<Id>,
    role_collections: BTreeMap<Id, [u8; 32]>,
    allowed_write_roles: BTreeSet<Id>,
    incomplete_roles: BTreeSet<Id>,
    try_blobs: BTreeMap<[u8; 32], Option<Vec<u8>>>,
    now_tai: [u8; 32],
    args: BTreeMap<String, Vec<u8>>,
    nested_keys: BTreeMap<Vec<String>, Result<Option<Vec<String>>, String>>,
    nested_args: BTreeMap<Vec<String>, Result<Vec<u8>, String>>,
    staged_role: RefCell<Option<Id>>,
    staged: RefCell<Fragment>,
    put_calls: RefCell<Vec<Vec<u8>>>,
    ops: RefCell<Vec<u32>>,
}

impl WriteHost {
    fn new(role: Id, writable: bool) -> Self {
        let mut allowed_roles = BTreeSet::new();
        allowed_roles.insert(role);
        let mut allowed_write_roles = BTreeSet::new();
        if writable {
            allowed_write_roles.insert(role);
        }
        Self {
            allowed_roles,
            role_collections: BTreeMap::from([(role, [0xAB; 32])]),
            allowed_write_roles,
            incomplete_roles: BTreeSet::new(),
            try_blobs: BTreeMap::new(),
            now_tai: [0x80; 32],
            args: BTreeMap::new(),
            nested_keys: BTreeMap::new(),
            nested_args: BTreeMap::new(),
            staged_role: RefCell::new(None),
            staged: RefCell::new(Fragment::empty()),
            put_calls: RefCell::new(Vec::new()),
            ops: RefCell::new(Vec::new()),
        }
    }

    fn handle(&self, op: u32, req: &[u8]) -> Result<Vec<u8>, String> {
        self.ops.borrow_mut().push(op);
        match op {
            8 => {
                self.put_calls.borrow_mut().push(req.to_vec());
                let handle = self.staged.borrow_mut().put::<RawBytes, _>(req.to_vec());
                Ok(handle.raw.to_vec())
            }
            9 => {
                let role = Id::new(req[0..16].try_into().unwrap()).ok_or("zero role")?;
                if !self.allowed_write_roles.contains(&role) {
                    return Err(format!("undeclared write_role {role:X}"));
                }
                if let Some(prev) = *self.staged_role.borrow() {
                    if prev != role {
                        return Err(format!("multi-role write {prev:X} vs {role:X}"));
                    }
                }
                let count = u32::from_le_bytes(req[16..20].try_into().unwrap()) as usize;
                assert_eq!(req.len(), 20 + count * 48);
                let mut rows = Vec::with_capacity(count);
                for i in 0..count {
                    let off = 20 + i * 48;
                    let attr =
                        Id::new(req[off..off + 16].try_into().unwrap()).ok_or("zero attr")?;
                    let val: [u8; 32] = req[off + 16..off + 48].try_into().unwrap();
                    rows.push(IntrinsicEntityRow::new(attr, val));
                }
                let (id, facts) = build_intrinsic_entity(rows);
                *self.staged.borrow_mut() += Fragment::rooted(id, facts);
                *self.staged_role.borrow_mut() = Some(role);
                let bytes: [u8; 16] = id.into();
                Ok(bytes.to_vec())
            }
            10 => {
                let role = Id::new(req[0..16].try_into().unwrap()).ok_or("zero role")?;
                if !self.allowed_write_roles.contains(&role) {
                    return Err(format!("undeclared write_role {role:X}"));
                }
                if let Some(prev) = *self.staged_role.borrow() {
                    if prev != role {
                        return Err(format!("multi-role write {prev:X} vs {role:X}"));
                    }
                }
                let entity = Id::new(req[16..32].try_into().unwrap()).ok_or("zero entity")?;
                let count = u32::from_le_bytes(req[32..36].try_into().unwrap()) as usize;
                assert_eq!(req.len(), 36 + count * 48);
                let mut facts = TribleSet::new();
                for i in 0..count {
                    let off = 36 + i * 48;
                    let attr =
                        Id::new(req[off..off + 16].try_into().unwrap()).ok_or("zero attr")?;
                    let val: [u8; 32] = req[off + 16..off + 48].try_into().unwrap();
                    facts.insert(&Trible::force(
                        &entity,
                        &attr,
                        &Inline::<inlineencodings::R256>::new(val),
                    ));
                }
                *self.staged.borrow_mut() += Fragment::rooted(entity, facts);
                *self.staged_role.borrow_mut() = Some(role);
                Ok(Vec::new())
            }
            19 => {
                let path = decode_path(req)?;
                match self.nested_keys.get(&path) {
                    None | Some(Ok(None)) => Ok(vec![0u8]),
                    Some(Ok(Some(keys))) => {
                        let mut out = vec![1u8];
                        out.extend_from_slice(&(keys.len() as u32).to_le_bytes());
                        for k in keys {
                            out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                            out.extend_from_slice(k.as_bytes());
                        }
                        Ok(out)
                    }
                    Some(Err(err)) => Err(err.clone()),
                }
            }
            20 => {
                let path = decode_path(req)?;
                match self.nested_args.get(&path) {
                    None => Ok(vec![0u8]),
                    Some(Ok(bytes)) => Ok(bytes.clone()),
                    Some(Err(err)) => Err(err.clone()),
                }
            }
            22 => {
                let raw: [u8; 32] = req.try_into().map_err(|_| "bad handle len".to_owned())?;
                match self.try_blobs.get(&raw) {
                    None => Err("blob was not projected".to_owned()),
                    Some(None) => Ok(vec![0u8]),
                    Some(Some(bytes)) => {
                        let mut out = Vec::with_capacity(1 + bytes.len());
                        out.push(1u8);
                        out.extend_from_slice(bytes);
                        Ok(out)
                    }
                }
            }
            11 => Ok(self.now_tai.to_vec()),
            12 => {
                let bytes: [u8; 16] = genid().id.into();
                Ok(bytes.to_vec())
            }
            13 => {
                let role = Id::new(req[0..16].try_into().unwrap()).ok_or("zero role")?;
                Ok(vec![u8::from(self.allowed_roles.contains(&role))])
            }
            18 => {
                let role = Id::new(req[0..16].try_into().unwrap()).ok_or("zero role")?;
                Ok(self
                    .role_collections
                    .get(&role)
                    .map(|h| h.to_vec())
                    .unwrap_or_default())
            }
            21 => {
                let role = Id::new(req[0..16].try_into().unwrap()).ok_or("zero role")?;
                if !self.allowed_roles.contains(&role) {
                    return Err(format!("role {role:x} not admitted"));
                }
                if self.incomplete_roles.contains(&role) {
                    return Err(format!("cannot read 1 selected foundation(s) of role {role:x}"));
                }
                Ok(Vec::new())
            }
            14 => {
                let key = std::str::from_utf8(req).map_err(|_| "bad utf8")?;
                Ok(self.args.get(key).cloned().unwrap_or_else(|| vec![0]))
            }
            17 => {
                let mut out = (self.args.len() as u32).to_le_bytes().to_vec();
                for k in self.args.keys() {
                    out.extend_from_slice(&(k.len() as u32).to_le_bytes());
                    out.extend_from_slice(k.as_bytes());
                }
                Ok(out)
            }
            other => Err(format!("unexpected op {other}")),
        }
    }

    fn run(&self, body: impl FnOnce(&Host) -> Result<String, String>) -> Outcome {
        unsafe extern "C" fn cb(
            ctx: *mut c_void,
            op: u32,
            req: *const u8,
            len: usize,
            out: *mut *mut u8,
            out_len: *mut usize,
        ) -> c_int {
            let host = &*ctx.cast::<WriteHost>();
            let req = if len == 0 {
                &[]
            } else {
                std::slice::from_raw_parts(req, len)
            };
            let (code, payload) = match host.handle(op, req) {
                Ok(bytes) => (0, bytes),
                Err(msg) => (-1, msg.into_bytes()),
            };
            *out_len = payload.len();
            let mut framed = (payload.len() as u64).to_le_bytes().to_vec();
            framed.extend_from_slice(&payload);
            *out = Box::into_raw(framed.into_boxed_slice()).cast::<u8>().add(8);
            code
        }
        unsafe extern "C" fn free(ptr: *mut u8) {
            let start = ptr.sub(8);
            let len = u64::from_le_bytes(std::slice::from_raw_parts(start, 8).try_into().unwrap());
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                start,
                8 + len as usize,
            )));
        }
        let host = unsafe { Host::new(cb, free, std::ptr::from_ref(self).cast_mut().cast()) };
        host.run(body)
    }
}

#[test]
fn intrinsic_staging_matches_entity_macro_id_and_uploads_only_fact_blobs() {
    let role = genid().id;
    let host = WriteHost::new(role, true);
    let label = "intrinsic-test-label";

    let expected = entity! { metadata::name: label };
    let expected_id = expected.root().unwrap();

    let outcome = host.run(|h| {
        let name_h = h.put::<UTF8String, _>(label.to_owned())?;
        let staged_id = h.stage_intrinsic(role, &[(metadata::name.id(), name_h.raw)])?;
        assert_eq!(staged_id, expected_id);
        Ok(format!("{staged_id:x}"))
    });
    assert_eq!(outcome, Outcome::Text(format!("{expected_id:x}")));
    assert_eq!(*host.staged_role.borrow(), Some(role));
    assert_eq!(host.staged.borrow().facts(), expected.facts());

    // Now test stage_fragment: metafact-only blobs must NOT be uploaded, and
    // Fragment::empty() must trigger zero host ops.
    let host2 = WriteHost::new(role, true);
    let frag = entity! { metadata::description: "fact-only-payload" };
    assert!(
        frag.blobs().len() > 1,
        "entity! should carry metafact blobs beside the content blob"
    );
    let outcome2 = host2.run(|h| {
        h.stage_fragment(role, &Fragment::empty())?;
        assert!(host2.ops.borrow().is_empty());
        h.stage_fragment(role, &frag)?;
        Ok("ok".to_owned())
    });
    assert_eq!(outcome2, Outcome::Text("ok".to_owned()));
    assert_eq!(
        host2.put_calls.borrow().as_slice(),
        &[b"fact-only-payload".to_vec()],
        "stage_fragment must upload only blobs referenced by content facts"
    );
    assert_eq!(host2.staged.borrow().facts(), frag.facts());
    let snap = host2.staged.borrow().blobs().clone().snapshot().unwrap();
    let h_raw = frag
        .facts()
        .iter()
        .next()
        .unwrap()
        .v::<triblespace::core::inline::encodings::UnknownInline>()
        .raw;
    let stored: Bytes = BlobStoreGet::get(
        &snap,
        Inline::<inlineencodings::Handle<RawBytes>>::new(h_raw),
    )
    .unwrap();
    assert_eq!(stored.as_ref(), b"fact-only-payload");
}

#[test]
fn clock_fresh_id_role_present_and_typed_args_round_trip() {
    let role = genid().id;
    let missing_role = genid().id;
    let mut host = WriteHost::new(role, false);
    host.args.insert(
        "title".to_owned(),
        [vec![2u8], b"hello world".to_vec()].concat(),
    );
    host.args.insert(
        "limit".to_owned(),
        [vec![4u8], (-42i64).to_le_bytes().to_vec()].concat(),
    );
    host.args.insert("bad_str".to_owned(), vec![1u8, 1u8]);

    let outcome = host.run(|h| {
        h.only_arguments(&["title", "limit", "bad_str"])?;
        assert_eq!(h.string("title")?.as_deref(), Some("hello world"));
        assert_eq!(h.string("absent")?, None);
        assert_eq!(h.integer("limit")?, Some(-42));
        assert_eq!(h.integer("absent")?, None);
        assert!(h.string("bad_str").is_err());
        assert!(h.integer("title").is_err());
        let now: Inline<NsTAIInterval> = h.now_tai()?;
        assert_eq!(now.raw, [0x80; 32]);
        let fresh = h.fresh_id()?;
        assert_ne!(fresh, role);
        assert!(h.role_present(role)?);
        assert!(!h.role_present(missing_role)?);
        assert_eq!(h.role_collection(role)?, Some([0xAB; 32]));
        assert_eq!(h.role_collection(missing_role)?, None);
        Ok("ok".to_owned())
    });
    assert_eq!(outcome, Outcome::Text("ok".to_owned()));
}

#[test]
fn undeclared_write_role_and_multi_role_failures_stop_immediately_and_win() {
    let role_a = genid().id;
    let role_b = genid().id;

    // Undeclared write_role: fails immediately, stops calling host, and Host::run returns it.
    let ro = WriteHost::new(role_a, false);
    let outcome = ro.run(|h| {
        let v: Inline<GenId> = role_a.to_inline();
        let err = h.stage_rooted(role_a, role_a, &[(metadata::tag.id(), v.raw)]);
        assert!(err.is_err());
        // Even if guest ignores error and tries again, host is never called a second time.
        let _ = h.fresh_id();
        Ok("guest tried to succeed anyway".to_owned())
    });
    match outcome {
        Outcome::Error(msg) => assert!(msg.contains("undeclared write_role"), "{msg}"),
        other => panic!("expected Error, got {other:?}"),
    }
    assert_eq!(ro.ops.borrow().as_slice(), &[10]);

    // Multi-role write: second role fails immediately.
    let mut rw = WriteHost::new(role_a, true);
    rw.allowed_write_roles.insert(role_b);
    let outcome = rw.run(|h| {
        let v: Inline<GenId> = role_a.to_inline();
        h.stage_rooted(role_a, role_a, &[(metadata::tag.id(), v.raw)])?;
        h.stage_rooted(role_b, role_b, &[(metadata::tag.id(), v.raw)])?;
        Ok("unreachable".to_owned())
    });
    match outcome {
        Outcome::Error(msg) => assert!(msg.contains("multi-role write"), "{msg}"),
        other => panic!("expected Error, got {other:?}"),
    }
    assert_eq!(rw.ops.borrow().as_slice(), &[10, 10]);
}

#[test]
fn require_complete_passes_complete_role_and_refuses_incomplete_or_undeclared() {
    let role = genid().id;
    let undeclared = genid().id;

    let ok_host = WriteHost::new(role, true);
    let outcome = ok_host.run(|h| {
        h.require_complete(role)?;
        Ok("complete".to_owned())
    });
    assert_eq!(outcome, Outcome::Text("complete".to_owned()));
    assert_eq!(ok_host.ops.borrow().as_slice(), &[21]);

    let mut incomplete_host = WriteHost::new(role, true);
    incomplete_host.incomplete_roles.insert(role);
    let outcome = incomplete_host.run(|h| {
        let err = h.require_complete(role);
        assert!(err.is_err());
        let _ = h.fresh_id();
        Ok("should not succeed".to_owned())
    });
    match outcome {
        Outcome::Error(msg) => assert!(msg.contains("cannot read 1 selected foundation"), "{msg}"),
        other => panic!("expected Error, got {other:?}"),
    }
    assert_eq!(incomplete_host.ops.borrow().as_slice(), &[21]);

    let undeclared_host = WriteHost::new(role, true);
    let outcome = undeclared_host.run(|h| {
        h.require_complete(undeclared)?;
        Ok("unreachable".to_owned())
    });
    match outcome {
        Outcome::Error(msg) => assert!(msg.contains("not admitted"), "{msg}"),
        other => panic!("expected Error, got {other:?}"),
    }
}

#[test]
fn try_get_raw_distinguishes_absent_empty_present_and_unprojected() {
    let role = genid().id;
    let missing_h = [0x11u8; 32];
    let empty_h = [0x22u8; 32];
    let present_h = [0x33u8; 32];
    let unprojected_h = [0x44u8; 32];

    let mut host = WriteHost::new(role, false);
    host.try_blobs.insert(missing_h, None);
    host.try_blobs.insert(empty_h, Some(Vec::new()));
    host.try_blobs.insert(present_h, Some(b"hello".to_vec()));

    let outcome = host.run(|h| {
        let texts = h.texts();
        assert!(texts.try_get_raw(missing_h).unwrap().is_none());
        let empty = texts.try_get_raw(empty_h).unwrap().expect("empty is present");
        assert!(empty.is_empty());
        let present = texts.try_get_raw(present_h).unwrap().expect("present");
        assert_eq!(present.as_ref(), b"hello");
        Ok("ok".to_owned())
    });
    assert_eq!(outcome, Outcome::Text("ok".to_owned()));

    let outcome = host.run(|h| {
        let _ = h.texts().try_get_raw(unprojected_h);
        Ok("unreachable".to_owned())
    });
    match outcome {
        Outcome::Error(msg) => assert!(msg.contains("was not projected"), "{msg}"),
        other => panic!("expected Error, got {other:?}"),
    }
}

fn decode_path(req: &[u8]) -> Result<Vec<String>, String> {
    if req.len() < 4 {
        return Err("path truncated".to_owned());
    }
    let count = u32::from_le_bytes(req[0..4].try_into().unwrap()) as usize;
    let mut off = 4usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let len = u32::from_le_bytes(req[off..off + 4].try_into().unwrap()) as usize;
        off += 4;
        let seg = std::str::from_utf8(&req[off..off + len])
            .map_err(|_| "bad utf8".to_owned())?
            .to_owned();
        off += len;
        out.push(seg);
    }
    assert_eq!(off, req.len());
    Ok(out)
}

#[test]
fn nested_path_arguments_distinguish_absent_empty_present_and_unknown() {
    let role = genid().id;
    let mut host = WriteHost::new(role, false);
    host.nested_keys.insert(
        vec!["patch".into()],
        Ok(Some(vec!["aliases".into(), "company".into(), "flag".into(), "count".into()])),
    );
    host.nested_keys
        .insert(vec!["bad".into()], Err("argument 'bad' must be an object".into()));
    host.nested_args
        .insert(vec!["patch".into(), "aliases".into()], Ok(vec![3, 0, 0, 0, 0]));
    let mut company = vec![2u8];
    company.extend_from_slice(b"Engines");
    host.nested_args
        .insert(vec!["patch".into(), "company".into()], Ok(company));
    host.nested_args
        .insert(vec!["patch".into(), "flag".into()], Ok(vec![1, 1]));
    let mut count = vec![4u8];
    count.extend_from_slice(&42i64.to_le_bytes());
    host.nested_args
        .insert(vec!["patch".into(), "count".into()], Ok(count));

    let outcome = host.run(|h| {
        assert!(!h.only_arguments_at(&["missing"], &["a"])?);
        assert!(h.only_arguments_at(&["patch"], &["aliases", "company", "flag", "count"])?);
        assert_eq!(h.optional_strings_at(&["patch", "aliases"])?, Some(Vec::new()));
        assert_eq!(h.optional_strings_at(&["patch", "omitted"])?, None);
        assert_eq!(h.string_at(&["patch", "company"])?, Some("Engines".to_owned()));
        assert_eq!(h.flag_at(&["patch", "flag"])?, Some(true));
        assert_eq!(h.integer_at(&["patch", "count"])?, Some(42));
        Ok("ok".to_owned())
    });
    assert_eq!(outcome, Outcome::Text("ok".to_owned()));

    let err = host.run(|h| {
        h.only_arguments_at(&["patch"], &["company"])?;
        Ok("unreachable".to_owned())
    });
    match err {
        Outcome::Error(msg) => assert!(msg.contains("unknown argument `patch.aliases`"), "{msg}"),
        other => panic!("expected Error, got {other:?}"),
    }

    let bad = host.run(|h| {
        h.only_arguments_at(&["bad"], &["a"])?;
        Ok("unreachable".to_owned())
    });
    match bad {
        Outcome::Error(msg) => assert!(msg.contains("must be an object"), "{msg}"),
        other => panic!("expected Error, got {other:?}"),
    }
}
