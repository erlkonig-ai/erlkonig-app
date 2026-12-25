//! Read-only admitted content-pair coverage for `config_preflight_workspace_destination`.
//!
//! Evaluates saved source roots and the proposed destination over the same frozen
//! snapshot used by the audience census. Never inspects commits or blobs for a
//! collection where this node lacks local READ standing, never mutates the pile,
//! and surveys the destination as an admitted source so an unadmitted claim in
//! the target can never hide a missing pair.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use faculties::storage::NodeId;
use serde_json::{Value, json};
use triblespace::core::collection::CollectionHandle;
use triblespace::core::collection::migration::{self, CommitPair, MigrationSurvey, Scope};
use triblespace::core::repo::KeyedCommitRead;
use triblespace::core::repo::pile::PileSnapshot;

use crate::node_store::ConfigView;

const MISSING_SAMPLE_LIMIT: usize = 16;

fn format_handle(raw: [u8; 32]) -> String {
    format!("blake3:{}", hex::encode(raw))
}

fn pair_set_digest(pairs: &BTreeSet<CommitPair>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"erlkonig/workspace-admitted-pairs/v1\0");
    hasher.update(&(pairs.len() as u64).to_le_bytes());
    for (data, metadata) in pairs {
        hasher.update(&data.raw);
        hasher.update(&metadata.raw);
    }
    format!("blake3:{}", hasher.finalize().to_hex())
}

/// Return a collection handle guaranteed not to appear in `avoid`, so
/// `migration::survey` / `survey_keyed` (which filter out `source == target`)
/// surveys every handle in `avoid` strictly as an admitted source.
fn sentinel_not_in(avoid: &[CollectionHandle]) -> CollectionHandle {
    let mut byte = 0u8;
    loop {
        let candidate = CollectionHandle::new([byte; 32]);
        if !avoid.contains(&candidate) {
            return candidate;
        }
        byte = byte.wrapping_add(1);
    }
}

fn survey_roots(
    snapshot: &PileSnapshot,
    signer: &NodeId,
    roots: &[CollectionHandle],
    target: CollectionHandle,
    count_signer: bool,
) -> Result<(MigrationSurvey, usize)> {
    match signer {
        NodeId::Keyed { public, .. } => {
            let keyed_signer = count_signer.then(|| public.get_handle());
            let survey = migration::survey_keyed(snapshot, roots, target, keyed_signer)
                .map_err(|error| anyhow::anyhow!("survey keyed roots: {error}"))?;
            Ok((survey, 0))
        }
        NodeId::Legacy(vk) => {
            let mut legacy_keyed = 0usize;
            for &root in roots {
                if !snapshot
                    .keyed_commits(root)
                    .map_err(|error| anyhow::anyhow!("inspect keyed commits: {error:?}"))?
                    .is_empty()
                {
                    legacy_keyed += 1;
                }
            }
            let legacy_signer = count_signer.then_some(*vk);
            let survey = migration::survey(snapshot, roots, target, legacy_signer)
                .map_err(|error| anyhow::anyhow!("survey legacy roots: {error}"))?;
            Ok((survey, legacy_keyed))
        }
    }
}

pub(super) fn inspect_coverage(
    view: &ConfigView,
    signer: &NodeId,
    sources: &BTreeSet<CollectionHandle>,
    destination: CollectionHandle,
    audience: &Value,
) -> Result<Value> {
    let outcome = |root: CollectionHandle, action: &str| -> Option<&str> {
        let key = format_handle(root.raw);
        audience["collections"][&key]["local_node"][action]["outcome"].as_str()
    };

    let destination_readable = outcome(destination, "read") == Some("met");
    let destination_writable = outcome(destination, "write") == Some("met");
    let unreadable_source_roots: Vec<String> = sources
        .iter()
        .copied()
        .filter(|root| outcome(*root, "read") != Some("met"))
        .map(|root| format_handle(root.raw))
        .collect();
    let sources_readable = unreadable_source_roots.is_empty();
    let snapshot = view.observed.snapshot();

    let dest_info = if destination_readable {
        let sentinel = sentinel_not_in(&[destination]);
        let (dest_survey, legacy_keyed_destination) =
            survey_roots(snapshot, signer, &[destination], sentinel, false)?;
        let dest_admitted = dest_survey.carried(Scope::Admitted);
        let dest_invalid: usize = dest_survey
            .sources()
            .iter()
            .map(|s| s.invalid_signatures())
            .sum();
        let unresident_destination_archives = migration::unresident(snapshot, &dest_admitted)
            .context("check destination commit archive residency")?;
        Some((
            dest_admitted,
            dest_survey.source_unavailable(),
            dest_survey.source_undecided().len(),
            dest_survey.unadmitted().len(),
            dest_invalid,
            unresident_destination_archives,
            legacy_keyed_destination,
        ))
    } else {
        None
    };

    let src_info = if sources_readable {
        let source_list: Vec<CollectionHandle> = sources.iter().copied().collect();
        let sentinel = sentinel_not_in(&source_list);
        let (src_survey, legacy_keyed_sources) =
            survey_roots(snapshot, signer, &source_list, sentinel, false)?;
        let src_admitted = src_survey.carried(Scope::Admitted);
        let src_invalid: usize = src_survey
            .sources()
            .iter()
            .map(|s| s.invalid_signatures())
            .sum();
        let (local_signer_outstanding, local_signer_target_undecided) =
            if destination_readable && destination_writable {
                let (signer_survey, _) =
                    survey_roots(snapshot, signer, &source_list, destination, true)?;
                (
                    Some(signer_survey.outstanding(Scope::Admitted).len()),
                    Some(signer_survey.undecided(Scope::Admitted).len()),
                )
            } else {
                (None, None)
            };
        Some((
            src_admitted,
            src_survey.source_unavailable(),
            src_survey.source_undecided().len(),
            src_survey.unadmitted().len(),
            src_invalid,
            legacy_keyed_sources,
            local_signer_outstanding,
            local_signer_target_undecided,
        ))
    } else {
        None
    };

    let comparison = match (&src_info, &dest_info) {
        (Some((src_admitted, ..)), Some((dest_admitted, ..))) => {
            let missing: BTreeSet<CommitPair> =
                src_admitted.difference(dest_admitted).copied().collect();
            let unresident_missing_archives = migration::unresident(snapshot, &missing)
                .context("check missing source commit archive residency")?;
            let sample: Vec<Value> = missing
                .iter()
                .take(MISSING_SAMPLE_LIMIT)
                .map(|(data, meta)| {
                    json!({
                        "data": format_handle(data.raw),
                        "metadata": format_handle(meta.raw),
                    })
                })
                .collect();
            Some((
                missing.len(),
                sample,
                missing.len() > MISSING_SAMPLE_LIMIT,
                unresident_missing_archives,
            ))
        }
        _ => None,
    };

    Ok(json!({
        "scope": "local_snapshot_only",
        "exhaustive": false,
        "complete_for_local_sources": sources_readable && destination_readable,
        "destination_readable": destination_readable,
        "unreadable_source_roots": unreadable_source_roots,
        "source_admitted_count": src_info.as_ref().map(|(s, ..)| s.len()),
        "source_admitted_digest": src_info.as_ref().map(|(s, ..)| pair_set_digest(s)),
        "source_unavailable": src_info.as_ref().map(|(_, u, ..)| *u),
        "source_undecided": src_info.as_ref().map(|(_, _, u, ..)| *u),
        "source_unadmitted": src_info.as_ref().map(|(_, _, _, u, ..)| *u),
        "source_invalid": src_info.as_ref().map(|(_, _, _, _, i, ..)| *i),
        "legacy_keyed_sources": src_info.as_ref().map(|(_, _, _, _, _, k, ..)| *k),
        "destination_admitted_count": dest_info.as_ref().map(|(d, ..)| d.len()),
        "destination_admitted_digest": dest_info.as_ref().map(|(d, ..)| pair_set_digest(d)),
        "destination_unavailable": dest_info.as_ref().map(|(_, u, ..)| *u),
        "destination_undecided": dest_info.as_ref().map(|(_, _, u, ..)| *u),
        "destination_unadmitted": dest_info.as_ref().map(|(_, _, _, u, ..)| *u),
        "destination_invalid": dest_info.as_ref().map(|(_, _, _, _, i, ..)| *i),
        "unresident_destination_archives": dest_info.as_ref().map(|(_, _, _, _, _, r, _)| *r),
        "legacy_keyed_destination": dest_info.as_ref().map(|(_, _, _, _, _, _, k)| *k),
        "missing_in_destination_count": comparison.as_ref().map(|(c, ..)| *c),
        "missing_in_destination_sample": comparison.as_ref().map(|(_, s, ..)| s),
        "missing_in_destination_truncated": comparison.as_ref().map(|(_, _, t, _)| *t),
        "unresident_missing_archives": comparison.as_ref().map(|(_, _, _, r)| *r),
        "local_signer_outstanding": src_info.as_ref().and_then(|(_, _, _, _, _, _, o, _)| *o),
        "local_signer_target_undecided": src_info.as_ref().and_then(|(_, _, _, _, _, _, _, u)| *u),
    }))
}
