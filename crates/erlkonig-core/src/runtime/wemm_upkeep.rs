//! Optional in-node declared WeMM upkeep and query responder sharing the
//! node's single `Storage` (zero second pile open, zero duplicate Archive BM25).

use anyhow::{Result, bail};
use std::time::Duration;

/// Default quiet window after Discord voice activity before background WeMM
/// index derivation resumes (matching the legacy external `wemm-yield.sh` 600s
/// cooldown without process-wide `SIGSTOP`).
pub const DEFAULT_VOICE_YIELD_QUIET: Duration = Duration::from_secs(600);

/// Explicit opt-in configuration for in-node declared WeMM upkeep.
/// Always compiled so callers (`StartupControl`, `erlkonig-cli`) can construct
/// and validate options uniformly; actual execution requires `feature = "wemm"`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WemmUpkeepConfig {
    /// Comma-separated model list in `faculties maintain --declared` syntax
    /// (`ROOT/profile` or `COLLECTION/ROOT/profile`).
    pub models: String,
    /// Copy weights to device memory (`WEMM_COPY_WEIGHTS=1`) rather than
    /// aliasing from the pile.
    pub copy_weights: bool,
    /// Optional decimal byte floor when copying weights (`WEMM_COPY_MIN_FREE`).
    pub copy_min_free_bytes: Option<u64>,
    /// Cadence between declared-index passes.
    pub poll_interval: Duration,
    /// Maximum concurrently bound WeMM models (`WEMM_MAX_BOUND`).
    pub max_bound: usize,
    /// Quiet window after Discord voice activity before background WeMM passes
    /// resume. Zero yields only while someone is present in voice or voice GPU
    /// work is actively running.
    pub voice_yield_quiet: Duration,
}

impl WemmUpkeepConfig {
    pub fn validate_basic(&self) -> Result<()> {
        if self.models.trim().is_empty() {
            bail!("--wemm-models must name at least one model (COLLECTION/ROOT/profile or ROOT/profile)");
        }
        if self.poll_interval.is_zero() {
            bail!("--wemm-poll must be at least 1 second");
        }
        if self.max_bound == 0 {
            bail!("--wemm-max-bound must be at least 1");
        }
        Ok(())
    }
}

#[cfg(feature = "wemm")]
mod enabled {
    use super::WemmUpkeepConfig;
    use anyhow::{Context, Result};
    use faculties::{
        discord::live::VoiceActivity,
        maintenance::{Sink, Upkeep},
        pile_watch::{BackingIdentity, run_until_stopped_or_replaced_serving},
        storage::Storage,
        wemm::{
            declared::{Binder, Config, Registration, SessionBinder},
            resident::SERVE_POLL,
        },
    };
    use std::{
        cell::{Cell, RefCell},
        ffi::OsString,
        path::{Path, PathBuf},
        sync::Arc,
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };
    use tokio::sync::watch;

    pub(crate) struct PreparedWemmUpkeep {
        pile: PathBuf,
        poll_interval: Duration,
        voice_yield_quiet: Duration,
        declared: Config,
        binder: SessionBinder,
        sink: Sink,
    }

    impl PreparedWemmUpkeep {
        pub(crate) fn prepare(storage: &Storage, config: &WemmUpkeepConfig) -> Result<Self> {
            config.validate_basic()?;
            let max_bound = OsString::from(config.max_bound.to_string());
            let models = OsString::from(config.models.clone());
            let declared = Config::from_env_values(
                Some(max_bound.as_os_str()),
                Some(models.as_os_str()),
                None,
                || Ok(None),
            )?
            .floor_retry(config.poll_interval);
            let copy_weights = OsString::from(if config.copy_weights { "1" } else { "0" });
            let copy_min_free = config
                .copy_min_free_bytes
                .map(|bytes| OsString::from(bytes.to_string()));
            let binder = SessionBinder::from_storage(
                storage.clone(),
                Some(copy_weights.as_os_str()),
                copy_min_free.as_deref(),
            )?;
            let sink: Sink = Arc::new(|line| eprintln!("{line}"));
            // Validate residence/model constraints synchronously before spawning.
            let _check = declared.check_residence(binder.keeps_every_bind())?;
            Ok(Self {
                pile: storage.path().to_path_buf(),
                poll_interval: config.poll_interval,
                voice_yield_quiet: config.voice_yield_quiet,
                declared,
                binder,
                sink,
            })
        }

        pub(crate) fn start(
            self,
            storage: Storage,
            voice_activity: Option<Arc<VoiceActivity>>,
            stop: watch::Receiver<bool>,
        ) -> Result<JoinHandle<Result<()>>> {
            self.start_with_serve_poll(storage, SERVE_POLL, voice_activity, stop)
        }

        pub(crate) fn start_with_serve_poll(
            self,
            storage: Storage,
            serve_poll: Duration,
            voice_activity: Option<Arc<VoiceActivity>>,
            stop: watch::Receiver<bool>,
        ) -> Result<JoinHandle<Result<()>>> {
            let registration =
                Registration::checked(self.declared, self.binder, self.sink.clone())?;
            let upkeep = Upkeep::alone(registration, self.sink);
            let pile = self.pile;
            let poll_interval = self.poll_interval;
            let voice_yield_quiet = self.voice_yield_quiet;
            thread::Builder::new()
                .name("erlkonig-wemm".into())
                .spawn(move || {
                    crate::resource_guard::background();
                    run_loop(
                        &pile,
                        storage,
                        upkeep,
                        poll_interval,
                        serve_poll,
                        voice_activity,
                        voice_yield_quiet,
                        stop,
                    )
                })
                .context("start in-node WeMM upkeep worker")
        }
    }

    pub(crate) fn run_loop<B>(
        pile: &Path,
        storage: Storage,
        upkeep: Upkeep<Registration<B>, ()>,
        poll_interval: Duration,
        serve_poll: Duration,
        voice_activity: Option<Arc<VoiceActivity>>,
        voice_yield_quiet: Duration,
        stop: watch::Receiver<bool>,
    ) -> Result<()>
    where
        B: Binder,
    {
        let upkeep = RefCell::new(upkeep);
        let result = run_loop_callbacks(
            pile,
            poll_interval,
            serve_poll,
            voice_activity,
            voice_yield_quiet,
            stop,
            || upkeep.borrow_mut().pass(&storage),
            || {
                let answered = storage.with_store(|store, signer, rt| {
                    upkeep.borrow().other().serve_queries(store, signer, rt)
                });
                match answered {
                    Ok(0) => {}
                    Ok(n) => eprintln!("erlkonig-wemm: answered {n} WeMM query(ies)"),
                    Err(error) => {
                        eprintln!("erlkonig-wemm: answering WeMM queries failed: {error:#}")
                    }
                }
                Ok(())
            },
        );
        // Never call `storage.close()` here: `Runtime::finish` joins all
        // workers first and closes the single shared `Storage` once.
        drop(upkeep.into_inner());
        result
    }

    pub(super) fn run_loop_callbacks(
        pile: &Path,
        poll_interval: Duration,
        serve_poll: Duration,
        voice_activity: Option<Arc<VoiceActivity>>,
        voice_yield_quiet: Duration,
        mut stop: watch::Receiver<bool>,
        mut on_pass: impl FnMut() -> Result<Option<Instant>>,
        mut on_serve: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let backing = BackingIdentity::of(pile)?;
        let yielding = Cell::new(false);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .context("build WeMM stop-watch runtime")?;
        run_until_stopped_or_replaced_serving(
            pile,
            &backing,
            poll_interval,
            serve_poll,
            || {
                if let Some(activity) = &voice_activity {
                    if let Some(wait) = activity.next_quiet_after(voice_yield_quiet) {
                        if !yielding.replace(true) {
                            eprintln!(
                                "erlkonig-wemm: deferring background upkeep while Discord voice is active"
                            );
                        }
                        return Ok(Some(Instant::now() + wait.min(Duration::from_secs(3))));
                    }
                    if yielding.replace(false) {
                        eprintln!(
                            "erlkonig-wemm: resuming background upkeep (Discord voice quiet)"
                        );
                    }
                }
                on_pass()
            },
            || {
                if voice_activity
                    .as_ref()
                    .is_some_and(|activity| activity.is_gpu_active())
                {
                    return Ok(());
                }
                on_serve()
            },
            |duration| {
                if *stop.borrow() {
                    return true;
                }
                if duration.is_zero() {
                    return false;
                }
                runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = stop.changed() => *stop.borrow(),
                        _ = tokio::time::sleep(duration) => *stop.borrow(),
                    }
                })
            },
        )
    }
}

#[cfg(feature = "wemm")]
pub(crate) use enabled::PreparedWemmUpkeep;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wemm_config_rejects_empty_models_zero_poll_and_zero_max_bound() {
        let valid = WemmUpkeepConfig {
            models: "25A3305015AC1B827E7856DE37DBF723/w4a4-vw4a16".into(),
            copy_weights: true,
            copy_min_free_bytes: None,
            poll_interval: Duration::from_secs(60),
            max_bound: 1,
            voice_yield_quiet: DEFAULT_VOICE_YIELD_QUIET,
        };
        assert!(valid.validate_basic().is_ok());

        let mut bad = valid.clone();
        bad.models = "   ".into();
        assert!(bad.validate_basic().is_err());

        let mut bad = valid.clone();
        bad.poll_interval = Duration::ZERO;
        assert!(bad.validate_basic().is_err());

        let mut bad = valid;
        bad.max_bound = 0;
        assert!(bad.validate_basic().is_err());
    }

    #[cfg(feature = "wemm")]
    #[test]
    fn prepared_wemm_rejects_bad_spec_and_multi_model_aliased() {
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("bad.pile");
        let storage = faculties::storage::Storage::shared(pile, None);
        let bad_spec = WemmUpkeepConfig {
            models: "not-a-valid-model-spec".into(),
            copy_weights: false,
            copy_min_free_bytes: None,
            poll_interval: Duration::from_secs(60),
            max_bound: 1,
            voice_yield_quiet: DEFAULT_VOICE_YIELD_QUIET,
        };
        assert!(PreparedWemmUpkeep::prepare(&storage, &bad_spec).is_err());

        let multi_aliased = WemmUpkeepConfig {
            models: "25A3305015AC1B827E7856DE37DBF723/w4a4-vw4a16,11111111111111111111111111111111/w4a4-vw4a16".into(),
            copy_weights: false,
            copy_min_free_bytes: None,
            poll_interval: Duration::from_secs(60),
            max_bound: 1,
            voice_yield_quiet: DEFAULT_VOICE_YIELD_QUIET,
        };
        assert!(PreparedWemmUpkeep::prepare(&storage, &multi_aliased).is_err());
    }

    #[cfg(feature = "wemm")]
    #[test]
    fn wemm_worker_shares_storage_runs_pass_and_stops_immediately_without_closing_storage() {
        use faculties::storage::Storage;
        use std::time::Instant;
        use tokio::sync::watch;
        use triblespace::core::repo::SnapshotSource;

        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("shared.pile");
        let key = dir.path().join("shared.key");
        let _signer = triblespace::core::signing_key_file::init(&key).unwrap();
        std::fs::File::create(&pile).unwrap();
        let init_pile = triblespace::core::repo::pile::Pile::open(&pile).unwrap();
        init_pile.close().unwrap();

        let storage = Storage::shared(pile.clone(), Some(key));
        let config = WemmUpkeepConfig {
            models: "25A3305015AC1B827E7856DE37DBF723/w4a4-vw4a16".into(),
            copy_weights: true,
            copy_min_free_bytes: None,
            poll_interval: Duration::from_secs(60),
            max_bound: 1,
            voice_yield_quiet: DEFAULT_VOICE_YIELD_QUIET,
        };
        let prepared = PreparedWemmUpkeep::prepare(&storage, &config).unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = prepared
            .start_with_serve_poll(storage.clone(), Duration::from_secs(5), None, stop_rx)
            .unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let t0 = Instant::now();
        stop_tx.send_replace(true);
        handle.join().unwrap().unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "wemm worker must stop immediately on shutdown signal, not wait 5s serve_poll or 60s poll_interval"
        );
        // Shared storage must still be open and usable after worker exits.
        storage
            .with_store(|store, _signer, _rt| {
                let _snap = store.snapshot()?;
                Ok(())
            })
            .unwrap();
        storage.close().unwrap();
    }

    #[cfg(feature = "wemm")]
    #[test]
    fn wemm_worker_defers_pass_during_voice_resumes_when_quiet_and_skips_serve_during_gpu_work() {
        use faculties::discord::live::VoiceActivity;
        use std::io::Write;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Instant;
        use tokio::sync::watch;

        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("yield.pile");
        std::fs::write(&pile, b"seed").unwrap();

        let activity = Arc::new(VoiceActivity::new());
        let gpu_guard = activity.begin_gpu_work();
        let passes = Arc::new(AtomicUsize::new(0));
        let serves = Arc::new(AtomicUsize::new(0));
        let (stop_tx, stop_rx) = watch::channel(false);

        let pile_clone = pile.clone();
        let activity_clone = Arc::clone(&activity);
        let passes_clone = Arc::clone(&passes);
        let serves_clone = Arc::clone(&serves);
        let handle = std::thread::spawn(move || {
            enabled::run_loop_callbacks(
                &pile_clone,
                Duration::from_secs(60),
                Duration::from_millis(20),
                Some(activity_clone),
                Duration::from_millis(80),
                stop_rx,
                || {
                    passes_clone.fetch_add(1, Ordering::AcqRel);
                    Ok(None)
                },
                || {
                    serves_clone.fetch_add(1, Ordering::AcqRel);
                    Ok(())
                },
            )
        });

        // While GPU voice work is active, neither background pass nor serve runs.
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(passes.load(Ordering::Acquire), 0);
        assert_eq!(serves.load(Ordering::Acquire), 0);

        // Dropping GPU work while a user is still present lets serve run on growth,
        // while background pass stays deferred.
        activity.set_present(true, 1);
        drop(gpu_guard);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&pile)
            .unwrap()
            .write_all(b"query")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while serves.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(serves.load(Ordering::Acquire) >= 1, "interactive serve must run once voice GPU work ends");
        assert_eq!(passes.load(Ordering::Acquire), 0, "background pass must stay deferred while user is present");

        // User leaves: after quiet cooldown (80ms) and recheck (<=3s), background pass runs.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        activity.set_present(false, now_ms);
        let deadline = Instant::now() + Duration::from_secs(5);
        while passes.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(passes.load(Ordering::Acquire) >= 1, "background pass must resume after quiet window");

        // Re-enter voice and confirm stop still wakes immediately (< 2s).
        activity.set_present(true, now_ms + 100);
        let t0 = Instant::now();
        stop_tx.send_replace(true);
        handle.join().unwrap().unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "yielding wemm worker must exit immediately on shutdown"
        );
    }
}
