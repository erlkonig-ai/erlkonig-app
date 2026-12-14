//! In-process Discord gateway, intake, voice, and hearing worker sharing the
//! Erlkonig owner's single open `SharedPile`.
//!
//! Replaces both the `/internal/discord-live` HTTP/JSON bridge and child-process
//! supervision: one binary, one process, one pile FD, zero intermediate codec.
//! Standalone `erlkonig discord-live [args...]` remains available as a direct
//! CLI forwarding to `faculties::discord::cli::run_from` over the pile itself.

use crate::status::Status;
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::watch;
use triblespace::core::id::Id;

const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_secs(5);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(30);
const HEALTHY_RESET_AFTER: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Entrypoint for `erlkonig discord-live [args...]`, forwarding straight into
/// `faculties::discord::cli::run_from(["discord", "live", ...])` over the pile.
pub fn run_command<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    let mut forwarded = vec![
        std::ffi::OsString::from("discord"),
        std::ffi::OsString::from("live"),
    ];
    forwarded.extend(args.into_iter().map(Into::into));
    faculties::discord::cli::run_from(forwarded)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SnowflakeInput {
    String(String),
    Number(u64),
}

fn parse_snowflake_input(input: SnowflakeInput) -> std::result::Result<NonZeroU64, String> {
    let raw = match input {
        SnowflakeInput::Number(n) => n,
        SnowflakeInput::String(s) => s
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid Discord snowflake {s:?}"))?,
    };
    NonZeroU64::new(raw).ok_or_else(|| "Discord snowflake must be non-zero".to_owned())
}

fn deserialize_opt_snowflake<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<NonZeroU64>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<SnowflakeInput>::deserialize(deserializer)?;
    opt.map(parse_snowflake_input)
        .transpose()
        .map_err(serde::de::Error::custom)
}

fn deserialize_vec_snowflakes<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<NonZeroU64>, D::Error>
where
    D: Deserializer<'de>,
{
    let list = Vec::<SnowflakeInput>::deserialize(deserializer)?;
    list.into_iter()
        .map(parse_snowflake_input)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(serde::de::Error::custom)
}

fn default_greeting() -> String {
    faculties::discord::live::DEFAULT_GREETING.to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDiscordLiveConfig {
    workspace: String,
    #[serde(default)]
    state_dir: Option<PathBuf>,
    #[serde(default, deserialize_with = "deserialize_opt_snowflake")]
    guild: Option<NonZeroU64>,
    #[serde(default, deserialize_with = "deserialize_opt_snowflake")]
    voice_channel: Option<NonZeroU64>,
    #[serde(default, deserialize_with = "deserialize_opt_snowflake")]
    announce: Option<NonZeroU64>,
    #[serde(default = "default_greeting")]
    greeting: String,
    #[serde(default, deserialize_with = "deserialize_vec_snowflakes")]
    intake_channels: Vec<NonZeroU64>,
    #[serde(default)]
    intake_dms: bool,
    #[serde(default)]
    hear: bool,
    #[serde(default, deserialize_with = "deserialize_vec_snowflakes")]
    hear_voice_messages_from: Vec<NonZeroU64>,
    #[serde(default)]
    voice_env: BTreeMap<String, String>,
}

/// Operator-supplied configuration for the in-process Discord live worker.
/// Replicated facts never provision or alter this configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiscordLiveConfig {
    pub workspace: String,
    pub state_dir: Option<PathBuf>,
    pub guild: Option<NonZeroU64>,
    pub voice_channel: Option<NonZeroU64>,
    pub announce: Option<NonZeroU64>,
    pub greeting: String,
    pub intake_channels: Vec<NonZeroU64>,
    pub intake_dms: bool,
    pub hear: bool,
    pub hear_voice_messages_from: Vec<NonZeroU64>,
    pub voice_env: BTreeMap<String, String>,
    #[serde(skip)]
    initial_backoff: Duration,
    #[serde(skip)]
    max_backoff: Duration,
    #[serde(skip)]
    gateway_url: Option<String>,
}

impl DiscordLiveConfig {
    pub fn from_json_file(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "discord-live config path must be absolute: {}",
            path.display()
        );
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read discord-live config {}", path.display()))?;
        let parsed: RawDiscordLiveConfig = serde_json::from_str(&raw)
            .with_context(|| format!("parse discord-live config {}", path.display()))?;
        let config = Self {
            workspace: parsed.workspace,
            state_dir: parsed.state_dir,
            guild: parsed.guild,
            voice_channel: parsed.voice_channel,
            announce: parsed.announce,
            greeting: parsed.greeting,
            intake_channels: parsed.intake_channels,
            intake_dms: parsed.intake_dms,
            hear: parsed.hear,
            hear_voice_messages_from: parsed.hear_voice_messages_from,
            voice_env: parsed.voice_env,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            gateway_url: None,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        Id::from_hex(&self.workspace).with_context(|| {
            format!(
                "discord-live workspace {:?} must be a 32-hex revision ID",
                self.workspace
            )
        })?;
        if let Some(dir) = &self.state_dir {
            ensure!(
                dir.is_absolute(),
                "discord-live state_dir must be absolute: {}",
                dir.display()
            );
        }
        ensure!(
            self.guild.is_some() == self.voice_channel.is_some(),
            "discord-live guild and voice_channel must be set together"
        );
        ensure!(
            self.announce.is_none() || self.voice_channel.is_some(),
            "discord-live announce requires guild and voice_channel"
        );
        ensure!(
            !self.hear || self.voice_channel.is_some(),
            "discord-live hear requires guild and voice_channel"
        );
        ensure!(
            self.hear_voice_messages_from.is_empty() || self.hear,
            "discord-live hear_voice_messages_from requires hear"
        );
        let wants_intake = !self.intake_channels.is_empty() || self.intake_dms || self.hear;
        if self.voice_channel.is_none() && !wants_intake {
            bail!(
                "discord-live config has nothing to run: set guild+voice_channel, intake_channels, or intake_dms"
            );
        }
        for key in self.voice_env.keys() {
            ensure!(
                !key.is_empty() && !key.contains('=') && !key.contains('\0'),
                "invalid discord-live voice_env key {key:?}"
            );
        }
        Ok(())
    }

    pub(crate) fn to_live_options(&self) -> faculties::discord::live::LiveOptions {
        faculties::discord::live::LiveOptions {
            state_dir: self.state_dir.clone(),
            guild: self.guild,
            voice_channel: self.voice_channel,
            announce: self.announce,
            greeting: self.greeting.clone(),
            intake_channels: self.intake_channels.clone(),
            intake_dms: self.intake_dms,
            hear: self.hear,
            hear_voice_messages_from: self.hear_voice_messages_from.clone(),
            voice_env: self.voice_env.clone(),
            gateway_url: self.gateway_url.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_gateway_url(mut self, url: impl Into<String>) -> Self {
        self.gateway_url = Some(url.into());
        self
    }
}

/// Resolve the pinned workspace on the owner's `SharedPile` and prepare a
/// `faculties::discord::live::Live` session synchronously (zero network I/O).
pub(crate) fn prepare_session(
    config: &DiscordLiveConfig,
    node: &super::SharedNode,
    shared_storage: &faculties::storage::Storage,
    signer: VerifyingKey,
) -> Result<faculties::discord::live::Live> {
    config.validate()?;
    let ws_id = Id::from_hex(&config.workspace).with_context(|| {
        format!(
            "discord-live workspace {:?} must be a 32-hex revision ID",
            config.workspace
        )
    })?;
    let workspace = super::with_node(node, |node| {
        node.config()?
            .workspace(ws_id)?
            .with_context(|| format!("discord-live workspace {ws_id:X} is unavailable"))
    })?;
    let pinned = shared_storage.clone().with_workspace(
        faculties::workspace::Workspace {
            id: workspace.id,
            anchor: workspace.anchor,
            label: workspace.label,
            routes: workspace.routes,
        },
        signer,
    );
    faculties::discord::live::prepare(Some(pinned), None, config.to_live_options())
}

pub(crate) fn spawn(
    config: DiscordLiveConfig,
    initial_live: faculties::discord::live::Live,
    node: super::SharedNode,
    shared_storage: faculties::storage::Storage,
    signer: VerifyingKey,
    stop: watch::Receiver<bool>,
    status: Arc<Mutex<Status>>,
) -> Result<JoinHandle<Result<()>>> {
    thread::Builder::new()
        .name("erlkonig-discord-live".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("start in-process discord-live async runtime")?;
            let mut pending_live = Some(initial_live);
            let mut backoff = config.initial_backoff;

            while !*stop.borrow() {
                let live = match pending_live.take() {
                    Some(live) => live,
                    None => match prepare_session(&config, &node, &shared_storage, signer) {
                        Ok(live) => live,
                        Err(error) => {
                            let problem = format!("{error:#}");
                            eprintln!("Erlkonig discord-live prepare failed: {problem}");
                            super::update(&status, |s| {
                                s.discord_live_running = false;
                                s.discord_live_restarts =
                                    s.discord_live_restarts.saturating_add(1);
                                s.discord_live_problem = Some(problem);
                            });
                            if sleep_interruptible(backoff, &stop) {
                                break;
                            }
                            backoff = (backoff * 2).min(config.max_backoff);
                            continue;
                        }
                    },
                };

                let started_at = Instant::now();
                eprintln!(
                    "Erlkonig discord-live started in-process (workspace {}).",
                    config.workspace
                );
                super::update(&status, |s| {
                    s.discord_live_running = true;
                    s.discord_live_problem = None;
                });

                let outcome = rt.block_on(faculties::discord::live::run_until(
                    live,
                    super::stopping(stop.clone()),
                ));

                if *stop.borrow() {
                    break;
                }

                let uptime = started_at.elapsed();
                if uptime >= HEALTHY_RESET_AFTER {
                    backoff = config.initial_backoff;
                }
                let why = match outcome {
                    Ok(()) => "ended unexpectedly".to_owned(),
                    Err(error) => format!("{error:#}"),
                };
                let problem = format!(
                    "discord-live stopped ({why}) after {}s; restarting in {}s",
                    uptime.as_secs(),
                    backoff.as_secs()
                );
                eprintln!("Erlkonig discord-live: {problem}");
                super::update(&status, |s| {
                    s.discord_live_running = false;
                    s.discord_live_restarts = s.discord_live_restarts.saturating_add(1);
                    s.discord_live_problem = Some(problem);
                });

                if sleep_interruptible(backoff, &stop) {
                    break;
                }
                backoff = (backoff * 2).min(config.max_backoff);
            }

            super::update(&status, |s| {
                s.discord_live_running = false;
            });
            rt.shutdown_timeout(Duration::from_secs(1));
            Ok(())
        })
        .context("spawn erlkonig-discord-live worker thread")
}

fn sleep_interruptible(duration: Duration, stop: &watch::Receiver<bool>) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if *stop.borrow() {
            return true;
        }
        thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
    *stop.borrow()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_accepts_string_and_numeric_snowflakes_and_rejects_bad_configs() {
        let dir = tempfile::tempdir().unwrap();
        let ws = format!("{:X}", *triblespace::core::id::genid());

        let good_cfg = dir.path().join("good.json");
        fs::write(
            &good_cfg,
            serde_json::json!({
                "workspace": ws,
                "state_dir": dir.path().join("state"),
                "guild": "100000000000000001",
                "voice_channel": 100000000000000002_u64,
                "intake_channels": ["100000000000000003", 100000000000000004_u64],
                "intake_dms": true,
                "hear": true,
                "hear_voice_messages_from": ["100000000000000005"],
                "voice_env": {
                    "FACULTIES_VOICE_BACKEND": "breeze",
                    "FACULTIES_BREEZE_REFERENCE_WAV": "files:0123456789abcdef0123456789abcdef"
                }
            })
            .to_string(),
        )
        .unwrap();
        let parsed = DiscordLiveConfig::from_json_file(&good_cfg).unwrap();
        assert_eq!(parsed.guild, NonZeroU64::new(100000000000000001));
        assert_eq!(parsed.voice_channel, NonZeroU64::new(100000000000000002));
        assert_eq!(
            parsed.intake_channels,
            vec![
                NonZeroU64::new(100000000000000003).unwrap(),
                NonZeroU64::new(100000000000000004).unwrap(),
            ]
        );
        assert!(parsed.intake_dms);
        assert!(parsed.hear);
        assert_eq!(
            parsed.hear_voice_messages_from,
            vec![NonZeroU64::new(100000000000000005).unwrap()]
        );

        // Reject unknown fields (e.g. old child-supervisor `args` or `env_file`).
        let legacy_cfg = dir.path().join("legacy.json");
        fs::write(
            &legacy_cfg,
            serde_json::json!({
                "workspace": ws,
                "args": ["--intake-dms"]
            })
            .to_string(),
        )
        .unwrap();
        assert!(DiscordLiveConfig::from_json_file(&legacy_cfg).is_err());

        // Reject relative state_dir, unpaired guild, hear without voice, empty config.
        for bad in [
            serde_json::json!({ "workspace": ws, "intake_dms": true, "state_dir": "relative" }),
            serde_json::json!({ "workspace": ws, "guild": "123" }),
            serde_json::json!({ "workspace": ws, "intake_dms": true, "hear": true }),
            serde_json::json!({ "workspace": ws }),
        ] {
            let p = dir.path().join("bad.json");
            fs::write(&p, bad.to_string()).unwrap();
            assert!(
                DiscordLiveConfig::from_json_file(&p).is_err(),
                "expected error for {bad}"
            );
        }
    }
}
