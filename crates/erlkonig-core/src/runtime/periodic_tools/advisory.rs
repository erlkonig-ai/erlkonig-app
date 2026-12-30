//! Evaluate the configured Avalanche view on the owner's existing clock.
//! This does not probe a provider or start a model. Only a change of band
//! causes a message. The rule owns the thresholds, the job owns the audience.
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
use std::collections::BTreeMap;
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
    active: BTreeMap<GroupKey, (i128, Id)>,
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
        let (snapshot, rules_root, quota_root) = storage.with_authored(|writer, runtime| {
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
            Ok((writer.store().snapshot()?, rules, quotas))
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
        self.observe(&rules, &quotas, revision, now, |text| {
            Message::with_storage(storage.clone()).send(&SendOptions { from, to, text })?;
            Ok(())
        })
    }

    fn observe(
        &mut self,
        rules: &impl TriblePattern,
        facts: &impl TriblePattern,
        revision: Id,
        now: i64,
        send: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let at = quota::unix_to_tai_ns(now);
        let mut next = self.active.clone();
        next.retain(|_, (reset, _)| *reset > at);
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
                    if next.insert(key, (reset, direction)) == Some((reset, direction)) {
                        continue;
                    }
                    // Never put raw account identifiers or incoming labels in news.
                    let provider = quota::known_provider_name(key.provider).unwrap();
                    let bucket = key
                        .bucket
                        .map(|h| format!("/{}", hex::encode(&h.raw[..4])))
                        .unwrap_or_default();
                    lines.push(format!("{provider} {}{bucket} {band}: {used:.1}% used, {elapsed:.1}% elapsed (reading {:x})", hex::encode(&key.account.raw[..4]), answer.target));
                }
            }
            if !lines.is_empty() {
                send(&format!(
                    "Weekly quota advisory. Prioritize useful work on underused allowances. No automatic throttle.\n{}",
                    lines.join("\n")
                ))?;
            }
        }
        self.active = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use faculties::{
        quota::Observation, rules::view::compile_view_revision, schemas::quota::PROVIDER_CODEX,
    };
    const NOW: i64 = 1_798_000_000;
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
        let mut check = |facts: &TribleSet, at, fail: bool| {
            watch.observe(
                view.fragment.facts(),
                facts,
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
        assert_eq!(calls[0].lines().count(), 2);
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
        let mut watch = Watch::default();
        for at in [NOW, NOW + 60] {
            watch.tick(&storage, &revision, "observer", "recipient", at)?;
        }
        let list = Message::with_storage(storage.clone()).list(&ListOptions::new("recipient"))?;
        assert_eq!(list.entries.len(), 1);
        assert!(list.entries[0].incoming);
        assert_eq!(list.entries[0].from_label, "observer");
        storage.close()?;
        Ok(())
    }
}
