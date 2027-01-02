//! Evaluate the configured Avalanche view on the owner's existing clock.
//! This does not probe a provider or start a model. Only a change of band
//! causes a message, or newly available committed work during underuse.
//! The rule owns the thresholds, the job owns the audience.
use anyhow::{Context, Result, ensure};
use faculties::{
    message::{Message, SendOptions},
    quota::{self, GroupKey},
    rules::view::evaluate_view,
    schemas::{
        quota::quota as attrs,
        rules::view::{PACE_OVER, PACE_UNDER},
    },
    storage::{Storage, stored_canonical_facts_complete},
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use triblespace::{core::repo::SnapshotSource, prelude::*};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub revision: String,
    pub from: String,
    pub to: String,
}

pub(super) fn validate(revision: &str, from: &str, to: &str) -> Result<()> {
    ensure!(
        Id::from_hex(revision).is_some(),
        "invalid quota view revision"
    );
    ensure!(
        !from.trim().is_empty() && !to.trim().is_empty(),
        "quota advisory needs a sender and recipient"
    );
    Ok(())
}

#[derive(Default)]
pub(super) struct Watch {
    // At most one active excursion per allowance. An unavailable observation
    // must not clear a prior alert and cause it to be repeated on recovery.
    active: BTreeMap<GroupKey, (i128, Id, BTreeSet<Id>)>,
    workspace: Option<Id>,
}

impl Watch {
    pub(super) fn tick(
        &mut self,
        storage: &Storage,
        revision: &str,
        from: &str,
        to: &str,
        now: i64,
    ) -> Result<()> {
        let revision = Id::from_hex(revision).context("invalid quota view revision")?;
        let workspace = storage
            .selected_workspace()
            .context("missing quota workspace")?
            .id;
        let (snapshot, rules_root, quota_root, goals_root) =
            storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let rules = storage.open_collection_read_as(
                    writer.store(),
                    faculties::schemas::rules::DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                let quotas = storage.open_collection_read_as(
                    writer.store(),
                    faculties::schemas::quota::DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                let goals = storage.open_collection_read_as(
                    writer.store(),
                    faculties::schemas::compass::DEFAULT_SCOPE_ID,
                    &node,
                    runtime,
                );
                Ok((writer.store().snapshot()?, rules, quotas, goals))
            })?;
        // Never hold the owner lock through a graph traversal or a send.
        let rules = stored_canonical_facts_complete(&snapshot, rules_root)?;
        let quotas = if rules_root.handle() == quota_root.handle() {
            rules.clone()
        } else {
            stored_canonical_facts_complete(&snapshot, quota_root)?
        };
        if self.workspace != Some(workspace) {
            self.workspace = Some(workspace);
            self.active.clear();
        }
        self.observe(
            &rules,
            &quotas,
            || {
                let goals_root = goals_root?;
                let goals = if goals_root.handle() == rules_root.handle() {
                    rules.clone()
                } else if goals_root.handle() == quota_root.handle() {
                    quotas.clone()
                } else {
                    stored_canonical_facts_complete(&snapshot, goals_root)?
                };
                Ok(unblocked_commitments(&goals))
            },
            revision,
            now,
            |text| {
                Message::with_storage(storage.clone()).send(&SendOptions { from, to, text })?;
                Ok(())
            },
        )
    }

    fn observe(
        &mut self,
        rules: &impl TriblePattern,
        facts: &impl TriblePattern,
        load_work: impl FnOnce() -> Result<BTreeSet<Id>>,
        revision: Id,
        now: i64,
        send: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let at = quota::unix_to_tai_ns(now);
        let mut next = self.active.clone();
        next.retain(|_, (reset, _, _)| *reset > at);
        let mut load_work = Some(load_work);
        let mut work = None;
        let empty_work = BTreeSet::new();
        let mut eligible = BTreeMap::new();
        for (key, row) in quota::latest_per_group(quota::observation_rows(facts)) {
            if key.window != quota::WEEK_SECS as i128 * 1_000_000_000
                || row.observed > at
                || row.observed
                    < quota::unix_to_tai_ns(now.saturating_sub(quota::STALE_AFTER_SECONDS))
                || quota::known_provider_name(key.provider).is_none()
            {
                continue;
            }
            let event = row.event;
            let mut values = find!((used: f64, reset: (i128, i128)), pattern!(facts, [{
                event @ attrs::used_percent: ?used, attrs::resets_at: ?reset,
            }]));
            let Some((used, (reset, end))) = values.next() else {
                continue;
            };
            if values.next().is_some()
                || !used.is_finite()
                || used < 0.0
                || reset != end
                || reset <= at
                || reset - key.window > row.observed
            {
                continue;
            }
            eligible
                .entry(event)
                .or_insert_with(Vec::new)
                .push((key, reset));
        }
        if !eligible.is_empty() {
            let targets = eligible.keys().copied().collect::<Vec<_>>();
            let result = evaluate_view(
                rules,
                revision,
                facts,
                &targets,
                quota::unix_point(now)?,
                4096,
            )?;
            let mut lines = Vec::new();
            for answer in result.answers {
                let Some(groups) = eligible.get(&answer.target) else {
                    continue;
                };
                for &(key, reset) in groups {
                    let band = match answer.pace_state {
                        Some(direction) if direction == PACE_UNDER => "behind",
                        Some(direction) if direction == PACE_OVER => "ahead",
                        None => {
                            next.remove(&key);
                            continue;
                        }
                        _ => continue,
                    };
                    let (Some(direction), Some(used), Some(elapsed)) = (
                        answer.pace_state,
                        answer.used_percent,
                        answer.elapsed_percent,
                    ) else {
                        continue;
                    };
                    let current_work = if direction == PACE_UNDER {
                        match work.get_or_insert_with(|| load_work.take().unwrap()()) {
                            Ok(work) => &*work,
                            Err(_) => continue,
                        }
                    } else {
                        &empty_work
                    };
                    let previous = next.get(&key);
                    let same_band =
                        previous.is_some_and(|(r, d, _)| *r == reset && *d == direction);
                    let new_work: Vec<Id> = current_work
                        .iter()
                        .copied()
                        .filter(|goal| !same_band || !previous.unwrap().2.contains(goal))
                        .collect();
                    next.insert(key, (reset, direction, current_work.clone()));
                    if (direction == PACE_UNDER && new_work.is_empty())
                        || (direction == PACE_OVER && same_band)
                    {
                        continue;
                    }
                    // Never put raw account identifiers or incoming labels in news.
                    let provider = quota::known_provider_name(key.provider).unwrap();
                    let bucket = key
                        .bucket
                        .map(|h| format!("/{}", hex::encode(&h.raw[..4])))
                        .unwrap_or_default();
                    lines.push(format!("{provider} {}{bucket} {band}: {used:.1}% used, {elapsed:.1}% elapsed (reading {:x})", hex::encode(&key.account.raw[..4]), answer.target));
                    if direction == PACE_UNDER {
                        lines.push(format!("Review unblocked commitments: {}. Criterion: one committed status head (legacy doing included), no standing blocker note. Check current work and priorities before choosing; this is not an assignment.", new_work.iter().map(|goal| format!("{goal:x}")).collect::<Vec<_>>().join(", ")));
                    }
                }
            }
            if !lines.is_empty() {
                send(&format!(
                    "Weekly quota advisory. Quota pace does not establish provider access or subscription validity. No automatic dispatch or throttle.\n{}",
                    lines.join("\n")
                ))?;
            }
        }
        self.active = next;
        if let Some(Err(error)) = work {
            return Err(error);
        }
        Ok(())
    }
}

/// Query the existing Goals lane and blocker semantics. Conflicting heads,
/// missing status, and curious work are deliberately not called ready.
fn unblocked_commitments(facts: &impl TriblePattern) -> BTreeSet<Id> {
    use faculties::{goals::read, schemas::compass};
    let blocked = read::blocked_goals(facts);
    let heads = compass::all_status_heads(facts);
    read::goal_ids(facts)
        .into_iter()
        .filter(|goal| {
            !blocked.contains(goal)
                && heads.get(goal).is_some_and(|heads| {
                    heads.len() == 1 && read::in_lane(&[heads[0].1], "committed")
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use faculties::{
        quota::Observation, rules::view::compile_view_revision, schemas::quota::PROVIDER_CODEX,
    };
    const NOW: i64 = 1_798_000_000;
    fn goal(facts: &mut TribleSet, name: &str, lane: &str) -> Id {
        let at = quota::unix_point(NOW).unwrap();
        let (mut fragment, id) = faculties::goals::goal_fragment(name, vec![], None, at).unwrap();
        fragment += faculties::goals::status_fragment(id, lane, &[], None, at).unwrap();
        *facts += fragment.into_facts();
        id
    }

    fn note(facts: &mut TribleSet, goal: Id, blocked: bool, supersedes: Vec<Id>, time: i64) -> Id {
        let (fragment, id) = faculties::goals::note_fragment(
            goal,
            "synthetic note",
            if blocked {
                vec!["blocked".into()]
            } else {
                vec![]
            },
            vec![],
            supersedes,
            None,
            quota::unix_point(time).unwrap(),
        )
        .unwrap();
        *facts += fragment.into_facts();
        id
    }

    #[test]
    fn ahead_and_on_pace_do_not_need_goals_and_partial_under_preserves_ahead() -> Result<()> {
        let view = compile_view_revision("weekly", include_str!("weekly-pace.rules"), None)?;
        let mut watch = Watch::default();
        let mut facts = TribleSet::new();
        let mut messages = Vec::new();
        record(&mut facts, "on-pace", 50.0, NOW, 604_800);
        watch.observe(
            view.fragment.facts(),
            &facts,
            || panic!("on-pace read Goals"),
            view.view_revision,
            NOW,
            |_| panic!("on-pace sent"),
        )?;
        record(&mut facts, "ahead", 90.0, NOW, 604_800);
        watch.observe(
            view.fragment.facts(),
            &facts,
            || panic!("ahead read Goals"),
            view.view_revision,
            NOW,
            |text| {
                messages.push(text.to_string());
                Ok(())
            },
        )?;
        assert_eq!(messages.len(), 1);
        // A second ahead crossing still delivers when an under allowance cannot
        // read Goals. The under allowance is not remembered as already nudged.
        record(&mut facts, "ahead-two", 90.0, NOW, 604_800);
        record(&mut facts, "under", 1.0, NOW, 604_800);
        for at in [NOW, NOW + 1] {
            assert!(
                watch
                    .observe(
                        view.fragment.facts(),
                        &facts,
                        || anyhow::bail!("Goals unavailable"),
                        view.view_revision,
                        at,
                        |text| {
                            messages.push(text.to_string());
                            Ok(())
                        }
                    )
                    .is_err()
            );
        }
        assert_eq!(messages.len(), 2);
        assert!(messages[1].contains("ahead") && !messages[1].contains("behind"));
        let mut work = TribleSet::new();
        goal(&mut work, "commitment after recovery", "committed");
        for at in [NOW + 2, NOW + 3] {
            watch.observe(
                view.fragment.facts(),
                &facts,
                || Ok(unblocked_commitments(&work)),
                view.view_revision,
                at,
                |text| {
                    messages.push(text.to_string());
                    Ok(())
                },
            )?;
        }
        assert_eq!(messages.len(), 3);
        assert!(messages[2].contains("behind") && !messages[2].contains("ahead"));
        Ok(())
    }

    #[test]
    fn work_becoming_available_rearms_unchanged_underuse() -> Result<()> {
        let view = compile_view_revision("weekly", include_str!("weekly-pace.rules"), None)?;
        let mut watch = Watch::default();
        let mut facts = TribleSet::new();
        let mut work = TribleSet::new();
        let mut messages = Vec::new();
        record(&mut facts, "account-a", 1.0, NOW, 604_800);
        let mut check = |work: &TribleSet, now| {
            watch
                .observe(
                    view.fragment.facts(),
                    &facts,
                    || Ok(unblocked_commitments(work)),
                    view.view_revision,
                    now,
                    |text| {
                        messages.push(text.to_string());
                        Ok(())
                    },
                )
                .unwrap();
            messages.len()
        };
        assert_eq!(check(&work, NOW), 0, "allowance without work is quiet");
        goal(&mut work, "idea", "curious");
        assert_eq!(check(&work, NOW + 1), 0);
        let ready = goal(&mut work, "commitment", "committed");
        assert_eq!(check(&work, NOW + 2), 1, "same quota, newly eligible work");
        assert_eq!(check(&work, NOW + 3), 1);
        note(&mut work, ready, false, vec![], NOW + 4);
        assert_eq!(check(&work, NOW + 4), 1, "progress notes do not nag");
        let blocker = note(&mut work, ready, true, vec![], NOW + 5);
        assert_eq!(check(&work, NOW + 5), 1);
        note(&mut work, ready, false, vec![blocker], NOW + 6);
        assert_eq!(check(&work, NOW + 6), 2);
        assert_eq!(check(&work, NOW + 7), 2);
        goal(&mut work, "another commitment", "committed");
        assert_eq!(check(&work, NOW + 8), 3);
        assert!(messages[0].contains(&format!("{ready:x}")));
        assert!(messages[0].contains("does not establish provider access"));
        Ok(())
    }

    #[test]
    fn work_before_allowance_waits_for_fresh_reading_and_new_reset() -> Result<()> {
        let view = compile_view_revision("weekly", include_str!("weekly-pace.rules"), None)?;
        let mut watch = Watch::default();
        let mut facts = TribleSet::new();
        let mut work = TribleSet::new();
        goal(&mut work, "ready first", "committed");
        let mut count = 0;
        let mut check = |facts: &TribleSet, now| {
            watch
                .observe(
                    view.fragment.facts(),
                    facts,
                    || Ok(unblocked_commitments(&work)),
                    view.view_revision,
                    now,
                    |_| {
                        count += 1;
                        Ok(())
                    },
                )
                .unwrap();
            count
        };
        assert_eq!(check(&facts, NOW), 0);
        record(
            &mut facts,
            "account-a",
            1.0,
            NOW - quota::STALE_AFTER_SECONDS - 1,
            604_800,
        );
        assert_eq!(check(&facts, NOW), 0);
        record(&mut facts, "account-a", 1.0, NOW, 604_800);
        assert_eq!(check(&facts, NOW), 1);
        assert_eq!(check(&facts, NOW + 1), 1);
        assert_eq!(
            check(&facts, NOW + 302_400),
            1,
            "expired reset cannot nudge"
        );
        let (fragment, _) = quota::observation_fragment(&Observation {
            provider: PROVIDER_CODEX,
            account: "account-a".into(),
            host: "one".into(),
            window_secs: 604800,
            observed_at: NOW + 302_401,
            used_percent: 1.0,
            resets_at: NOW + 604_800,
            bucket: None,
        })?;
        facts += fragment.into_facts();
        assert_eq!(check(&facts, NOW + 302_401), 2);
        assert_eq!(check(&facts, NOW + 302_402), 2);
        Ok(())
    }

    #[test]
    fn work_criterion_excludes_forks_blockers_and_missing_status() -> Result<()> {
        let mut facts = TribleSet::new();
        for lane in ["curious", "achieved", "maintenance", "abandoned"] {
            goal(&mut facts, lane, lane);
        }
        let ready = goal(&mut facts, "ready", "committed");
        let blocked = goal(&mut facts, "blocked", "committed");
        note(&mut facts, blocked, true, vec![], NOW);
        let fork = goal(&mut facts, "fork", "committed");
        facts += faculties::goals::status_fragment(
            fork,
            "achieved",
            &[],
            None,
            quota::unix_point(NOW + 1)?,
        )?
        .into_facts();
        let (fragment, _) = faculties::goals::goal_fragment(
            "missing status",
            vec![],
            None,
            quota::unix_point(NOW)?,
        )?;
        facts += fragment.into_facts();
        let (mut fragment, legacy) =
            faculties::goals::goal_fragment("legacy", vec![], None, quota::unix_point(NOW)?)?;
        fragment += faculties::goals::legacy_status_fragment(
            legacy,
            "doing",
            None,
            quota::unix_point(NOW)?,
        )?;
        facts += fragment.into_facts();
        assert_eq!(
            unblocked_commitments(&facts),
            BTreeSet::from([ready, legacy])
        );
        Ok(())
    }
    fn record(facts: &mut TribleSet, account: &str, used: f64, timestamp: i64, window: u64) {
        let (f, _) = quota::observation_fragment(&Observation {
            provider: PROVIDER_CODEX,
            account: account.into(),
            host: "one".into(),
            window_secs: window,
            observed_at: timestamp,
            used_percent: used,
            resets_at: NOW + 302_400,
            bucket: None,
        })
        .unwrap();
        *facts += f.into_facts();
    }

    #[test]
    fn quota_advisory_crosses_with_time_rearms_and_retries_failed_delivery() -> Result<()> {
        let view = compile_view_revision("weekly", include_str!("weekly-pace.rules"), None)?;
        let mut watch = Watch::default();
        let mut calls = Vec::new();
        let mut facts = TribleSet::new();
        let mut work = TribleSet::new();
        goal(&mut work, "existing work", "committed");
        let mut check = |facts: &TribleSet, at, fail: bool| {
            watch.observe(
                view.fragment.facts(),
                facts,
                || Ok(unblocked_commitments(&work)),
                view.view_revision,
                at,
                |text| {
                    calls.push(text.to_string());
                    ensure!(!fail, "delivery failed");
                    Ok(())
                },
            )
        };
        // Same reading crosses the lower threshold purely as the clock advances.
        record(&mut facts, "account-a", 40.01, NOW, 604_800);
        record(&mut facts, "short", 99.0, NOW, 18_000);
        record(&mut facts, "old", 99.0, NOW - 25_000, 604_800);
        record(&mut facts, "future", 99.0, NOW + 3600, 604_800);
        check(&facts, NOW, false)?;
        assert!(check(&facts, NOW + 90, true).is_err());
        check(&facts, NOW + 91, false)?;
        check(&facts, NOW + 92, false)?;
        record(&mut facts, "account-a", 40.02, NOW + 190, 604_800);
        check(&facts, NOW + 190, false)?;
        record(&mut facts, "account-a", 50.0, NOW + 200, 604_800);
        check(&facts, NOW + 200, false)?;
        record(&mut facts, "account-a", 39.0, NOW + 210, 604_800);
        record(&mut facts, "account-b", 82.0, NOW + 210, 604_800);
        check(&facts, NOW + 210, false)?;
        check(&facts, NOW + 302_400, false)?;
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[0].lines().count(), 3);
        assert!(calls[1].contains("behind") && !calls[1].contains("ahead"));
        assert!(calls[2].contains("behind") && calls[2].contains("ahead"));
        assert!(!calls[2].contains("account-a"));
        Ok(())
    }

    #[test]
    fn quota_advisory_config_pins_rule_and_audience() -> Result<()> {
        let d = tempfile::tempdir()?;
        let path = d.path().join("jobs.json");
        let mut cfg = serde_json::json!({"jobs":[{"name":"weekly","kind":"quota_advisory","workspace":"private","every_secs":60,"arguments":{"from":"observer","to":"group","revision":format!("{:x}",*genid())}}]});
        std::fs::write(&path, cfg.to_string())?;
        let parsed = super::super::PeriodicToolsConfig::from_json_file(&path)?;
        assert_eq!(parsed.jobs[0].tool_label(), "quota_advisory");
        cfg["jobs"][0]["arguments"]["revision"] = serde_json::json!("short");
        std::fs::write(&path, cfg.to_string())?;
        assert!(super::super::PeriodicToolsConfig::from_json_file(&path).is_err());
        Ok(())
    }
    #[test]
    fn quota_advisory_delivers_once_in_the_selected_workspace() -> Result<()> {
        check_delivery(false)?;
        check_delivery(true)
    }

    fn check_delivery(direct: bool) -> Result<()> {
        use crate::node_store::NodeStore;
        use faculties::{
            message::ListOptions,
            relations::{ProfileInput, operations::Relations},
        };
        use triblespace::core::signing_key_file;
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("node.pile");
        let key = temp.path().join("node.key");
        std::fs::File::create(&path)?;
        let signer = signing_key_file::init(&key)?;
        let mut node = NodeStore::open(&path, signer)?;
        let cfg = node.config()?;
        node.create_workspace(&cfg, "team")?;
        let mut ws = node.config()?.select_workspace("team")?;
        if direct {
            use crate::node_schema as schema;
            use faculties::schemas::{config::config, workspace::PROJECT_DESTINATION};
            use triblespace::core::{metadata, repo::StorageFlush};
            let root = ws.routes[&faculties::schemas::quota::DEFAULT_SCOPE_ID];
            let route = entity! { metadata::tag: PROJECT_DESTINATION, config::selects: root };
            let edit = entity! {
                metadata::tag: schema::WORKSPACE, config::anchor: ws.anchor,
                metadata::name: ws.label.as_str(), schema::enrolled: true,
                metadata::supersedes: ws.id, schema::workspace_route*: route,
            };
            node.writer.commit(&mut node.pile, node.config, edit)?;
            node.pile.flush()?;
            ws = node.config()?.select_workspace("team")?;
            assert!(ws.routes.values().all(|h| *h == root));
        }
        let id = node.writer.id();
        let goals_root = ws.routes[&faculties::schemas::compass::DEFAULT_SCOPE_ID];
        node.close()?;
        let storage = Storage::new(path, Some(key)).with_workspace(ws, id);
        let relations = Relations::with_storage(storage.clone());
        for label in ["observer", "recipient"] {
            relations.add(
                ProfileInput {
                    label: label.into(),
                    ..Default::default()
                },
                None,
                &[],
            )?;
        }
        let rules = compile_view_revision("weekly", include_str!("weekly-pace.rules"), None)?;
        let revision = format!("{:x}", rules.view_revision);
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = storage.open_collection_write_as(
                writer.store(),
                faculties::schemas::rules::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            writer.commit(collection, rules.fragment)?;
            writer.ensure_downstream(collection)?;
            Ok(())
        })?;
        quota::Quota::with_storage(storage.clone()).record(Observation {
            provider: PROVIDER_CODEX,
            account: "account-a".into(),
            host: "one".into(),
            window_secs: 604800,
            observed_at: NOW,
            used_percent: 1.0,
            resets_at: NOW + 302400,
            bucket: None,
        })?;
        faculties::goals::Goals::with_storage(storage.clone()).add(
            "existing commitment",
            faculties::goals::AddOptions {
                status: "committed",
                ..Default::default()
            },
        )?;
        let mut watch = Watch::default();
        for at in [NOW, NOW + 60] {
            watch.tick(&storage, &revision, "observer", "recipient", at)?;
        }
        let list = Message::with_storage(storage.clone()).list(&ListOptions::new("recipient"))?;
        assert_eq!(list.entries.len(), 1);
        assert!(list.entries[0].incoming);
        assert_eq!(list.entries[0].from_label, "observer");

        // A newly committed goal has a blocker whose signed foundation arrives
        // before its bytes. The real caller must neither call it ready nor consume
        // its later eligibility. Exercise both separate and unified role roots.
        let goals = faculties::goals::Goals::with_storage(storage.clone());
        let second = goals
            .add(
                "second commitment",
                faculties::goals::AddOptions {
                    status: "committed",
                    ..Default::default()
                },
            )?
            .goal;
        let (blocker, blocker_id) = faculties::goals::note_fragment(
            second,
            "blocked remotely",
            vec!["blocked".into()],
            vec![],
            vec![],
            None,
            quota::unix_point(NOW + 61)?,
        )?;
        use triblespace::core::{
            collection::{CollectionRecord, CollectionStore, CollectionStoreExt},
            repo::{BlobStoreGet, BlobStoreList, BlobStorePut, memoryrepo::MemoryRepo},
        };
        let mut remote = storage.with_store(|store, signer, _| {
            let collection =
                Collection::<blobencodings::SimpleArchive>::open(&store.snapshot()?, goals_root)?;
            let mut remote = MemoryRepo::default();
            let commit = remote.commit(collection, signer, blocker)?;
            store.insert(CollectionRecord::Commit(commit))?;
            Ok(remote)
        })?;
        let before = watch.active.clone();
        for at in [NOW + 61, NOW + 62] {
            assert!(
                watch
                    .tick(&storage, &revision, "observer", "recipient", at)
                    .is_err()
            );
            assert_eq!(
                watch.active, before,
                "partial reads cannot consume or rearm a nudge"
            );
        }
        storage.with_store(|store, _, _| {
            let snap = remote.snapshot()?;
            for blob in snap.blobs() {
                let handle = blob?.handle;
                store.put::<blobencodings::UnknownBlob, _>(
                    snap.get::<triblespace::core::blob::Bytes, _>(handle)?,
                )?;
            }
            Ok(())
        })?;
        // Bytes arriving is not index maintenance. The read stays incomplete
        // until the ordinary writer maintains the stored canonical view.
        assert!(
            watch
                .tick(&storage, &revision, "observer", "recipient", NOW + 63)
                .is_err()
        );
        assert_eq!(watch.active, before);
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = storage.open_collection_read_as(
                writer.store(),
                faculties::schemas::compass::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            writer.ensure_downstream(collection)?;
            Ok(())
        })?;
        watch.tick(&storage, &revision, "observer", "recipient", NOW + 63)?;
        assert_eq!(
            Message::with_storage(storage.clone())
                .list(&ListOptions::new("recipient"))?
                .entries
                .len(),
            1
        );
        goals.note(
            &format!("{second:x}"),
            "blocker cleared",
            faculties::goals::NoteOptions {
                supersedes: &[format!("{blocker_id:x}")],
                ..Default::default()
            },
        )?;
        for at in [NOW + 64, NOW + 65] {
            watch.tick(&storage, &revision, "observer", "recipient", at)?;
        }
        assert_eq!(
            Message::with_storage(storage.clone())
                .list(&ListOptions::new("recipient"))?
                .entries
                .len(),
            2
        );
        storage.close()?;
        Ok(())
    }
}
