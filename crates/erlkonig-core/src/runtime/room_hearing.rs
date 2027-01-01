//! Operator-configured room worker sharing the owner's Storage and pile handle.
use crate::status::Status;
use anyhow::{Context, Result, ensure};
use faculties::hear::room::{
    RoomAddressingConfig,
    live::{
        self, RoomHearingModelSource, RoomHearingOptions, RoomHearingSession, RoomHearingState,
        RoomMicSource,
    },
};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
enum ModelSource {
    CollectionRoot(String),
    PilePath(PathBuf),
}
impl ModelSource {
    fn resolve(&self) -> Result<RoomHearingModelSource> {
        Ok(match self {
            Self::PilePath(p) => {
                ensure!(p.is_absolute(), "model path must be absolute");
                RoomHearingModelSource::PilePath(p.clone())
            }
            Self::CollectionRoot(s) => {
                let bytes: [u8; 16] = hex::decode(s)
                    .context("model root hex")?
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("model root must be 16 bytes"))?;
                RoomHearingModelSource::CollectionRoot(
                    triblespace::prelude::Id::new(bytes).context("zero model root")?,
                )
            }
        })
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoomHearingConfig {
    #[cfg(test)]
    #[serde(skip)]
    pub(crate) runner: Option<
        fn(RoomHearingSession, &AtomicBool, &mut dyn FnMut(&live::RoomHearingHealth)) -> Result<()>,
    >,
    pub workspace: String,
    /// Pull the microphone from Soma's HTTP capture at this origin ...
    #[serde(default)]
    soma_url: Option<String>,
    /// ... or take it from this body's pushes into the node's organ over
    /// organ-live/1 (its endpoint id). Exactly one of the two.
    #[serde(default)]
    organ_sender: Option<String>,
    /// The room this body speaks for: say requests addressed to it
    /// (`discord_say` with `room`) are spoken through the organ sender's
    /// speaker, with Discord live's speech worker. One room speaker per
    /// (workspace, room).
    #[serde(default)]
    room: Option<String>,
    from: String,
    to: String,
    #[serde(default)]
    header: String,
    #[serde(default)]
    flush_notes_on_end: bool,
    #[serde(default)]
    addressing: RoomAddressingConfig,
    #[serde(default)]
    transcribe: bool,
    silero_vad: ModelSource,
    campplus: ModelSource,
    #[serde(default)]
    overlap: Option<ModelSource>,
    #[serde(default)]
    min_guest_enroll_dur_s: f32,
    #[serde(default = "default_backoff")]
    reconnect_backoff_ms: u64,
}
fn default_backoff() -> u64 {
    250
}
impl RoomHearingConfig {
    pub fn from_json_file(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "room-hearing config path must be absolute"
        );
        let config: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        config.validate()?;
        Ok(config)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.workspace.trim().is_empty(),
            "room-hearing workspace required"
        );
        if let Some(room) = &self.room {
            ensure!(
                self.organ_sender.is_some(),
                "a room speaks through its body: room needs organ_sender"
            );
            faculties::discord::SayPlace::Room(room.clone()).validate()?;
        }
        self.options()?.validate()
    }
    /// The organ sender this room listens to, when it listens through the organ.
    pub fn organ_sender(&self) -> Option<&str> {
        self.organ_sender.as_deref()
    }
    /// The room it speaks for, when it speaks (through the organ sender).
    pub fn room(&self) -> Option<&str> {
        self.room.as_deref()
    }
    fn options(&self) -> Result<RoomHearingOptions> {
        let mic = match (&self.soma_url, &self.organ_sender) {
            (Some(url), None) => RoomMicSource::Soma(url.clone()),
            (None, Some(sender)) => RoomMicSource::Organ {
                sender: sender.clone(),
            },
            _ => anyhow::bail!("room hearing needs exactly one of soma_url and organ_sender"),
        };
        Ok(RoomHearingOptions {
            mic,
            from: self.from.clone(),
            to: self.to.clone(),
            header: self.header.clone(),
            flush_notes_on_end: self.flush_notes_on_end,
            addressing: self.addressing.clone(),
            transcribe: self.transcribe,
            silero_vad: self.silero_vad.resolve()?,
            campplus: self.campplus.resolve()?,
            overlap: self
                .overlap
                .as_ref()
                .map(ModelSource::resolve)
                .transpose()?,
            min_guest_enroll_dur_s: self.min_guest_enroll_dur_s,
            reconnect_backoff_ms: self.reconnect_backoff_ms,
        })
    }
}
pub(crate) fn prepare_session(
    config: &RoomHearingConfig,
    node: &super::SharedNode,
    storage: &faculties::storage::Storage,
    signer: faculties::storage::NodeId,
    discord: Option<&faculties::discord::live::Live>,
) -> Result<RoomHearingSession> {
    config.validate()?;
    let workspace = super::with_node(node, |n| n.config()?.select_workspace(&config.workspace))?;
    let prepare = live::prepare;
    #[cfg(test)]
    let prepare = if config.runner.is_some() { live::prepare_validated } else { prepare };
    let mut session = prepare(storage.clone().with_workspace(workspace, signer), config.options()?)?;
    if let Some(live) = discord {
        live.share_hearing(&mut session)?;
    }
    Ok(session)
}
pub(crate) fn spawn(
    config: RoomHearingConfig,
    session: RoomHearingSession,
    stop: tokio::sync::watch::Receiver<bool>,
    status: Arc<Mutex<Status>>,
) -> Result<JoinHandle<Result<()>>> {
    Ok(thread::Builder::new()
        .name("erlkonig-room-hearing".into())
        .spawn(move || {
            let cancelled = AtomicBool::new(*stop.borrow());
            let finished = AtomicBool::new(false);
            thread::scope(|scope| {
                let flag = &cancelled;
                let done = &finished;
                scope.spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        if *stop.borrow() || stop.has_changed().is_err() {
                            flag.store(true, Ordering::Relaxed);
                            break;
                        }
                        thread::sleep(Duration::from_millis(25));
                    }
                });
                struct Finished<'a>(&'a AtomicBool);
                impl Drop for Finished<'_> {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::Relaxed);
                    }
                }
                let _finished = Finished(&finished);
                let mut observe = |health: &live::RoomHearingHealth| {
                    super::update(&status, |s| {
                        s.room_hearing_running = matches!(
                            health.state,
                            RoomHearingState::Starting
                                | RoomHearingState::Listening
                                | RoomHearingState::Reconnecting
                        );
                        s.room_hearing_state = format!("{:?}", health.state).to_lowercase();
                        s.room_hearing_utterances = health.utterances_observed;
                        s.room_hearing_wakes = health.wakes_emitted;
                        s.room_hearing_reconnects = health.reconnects;
                        s.room_hearing_problem = health.last_error.clone();
                    })
                };
                #[cfg(test)]
                let outcome = match config.runner {
                    Some(run) => run(session, &cancelled, &mut observe),
                    None => live::run_until(session, &cancelled, &mut observe),
                };
                #[cfg(not(test))]
                let outcome = {
                    let _ = config;
                    live::run_until(session, &cancelled, &mut observe)
                };
                finished.store(true, Ordering::Relaxed);
                if let Err(error) = &outcome {
                    eprintln!("room hearing stopped: {error:#}");
                    super::update(&status, |s| {
                        s.room_hearing_running = false;
                        s.room_hearing_state = "failed".into();
                        s.room_hearing_problem = Some(format!("{error:#}"));
                    });
                }
                outcome
            })
        })?)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn value() -> serde_json::Value {
        serde_json::json!({"workspace":"private", "soma_url":"http://127.0.0.1:9999", "from":"listener", "to":"table", "silero_vad":{"PilePath":"/models/vad.pile"}, "campplus":{"PilePath":"/models/camp.pile"}})
    }
    #[test]
    fn room_hearing_config_validates_boundaries() {
        let base = value();
        serde_json::from_value::<RoomHearingConfig>(base.clone())
            .unwrap()
            .validate()
            .unwrap();
        for (key, val) in [
            ("soma_url", serde_json::json!("file:///tmp/x")),
            ("soma_url", serde_json::json!("http://user:pass@localhost")),
            ("workspace", serde_json::json!(" ")),
            ("from", serde_json::json!("")),
            ("to", serde_json::json!("")),
            ("min_guest_enroll_dur_s", serde_json::json!(-1)),
            ("silero_vad", serde_json::json!({"PilePath":"relative"})),
            ("campplus", serde_json::json!({"CollectionRoot":"bad"})),
            ("addressing", serde_json::json!({"follow_up_window_s":-1})),
        ] {
            let mut v = base.clone();
            v[key] = val;
            assert!(
                serde_json::from_value::<RoomHearingConfig>(v)
                    .unwrap()
                    .validate()
                    .is_err(),
                "{key}"
            );
        }
        let mut v = base;
        v["unexpected"] = true.into();
        assert!(serde_json::from_value::<RoomHearingConfig>(v).is_err());
        assert!(RoomHearingConfig::from_json_file(Path::new("relative.json")).is_err());
        assert!(serde_json::from_str::<RoomHearingConfig>("{").is_err());
    }
}
