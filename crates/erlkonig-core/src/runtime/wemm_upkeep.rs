//! Optional in-node declared WeMM upkeep and query responder borrowing the
//! node's single `SharedPile` through its own dedicated `Storage` session
//! (zero second pile open, zero outer session-mutex contention with MCP,
//! Discord, or delivery, and zero duplicate Archive BM25).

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
            bail!(
                "--wemm-models must name at least one model (COLLECTION/ROOT/profile or ROOT/profile)"
            );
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
        storage: Storage,
        poll_interval: Duration,
        voice_yield_quiet: Duration,
        declared: Config,
        binder: SessionBinder,
        sink: Sink,
    }

    impl PreparedWemmUpkeep {
        pub(crate) fn prepare(storage: Storage, config: &WemmUpkeepConfig) -> Result<Self> {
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
            let pile = storage.path().to_path_buf();
            Ok(Self {
                pile,
                storage,
                poll_interval: config.poll_interval,
                voice_yield_quiet: config.voice_yield_quiet,
                declared,
                binder,
                sink,
            })
        }

        pub(crate) fn start(
            self,
            voice_activity: Option<Arc<VoiceActivity>>,
            stop: watch::Receiver<bool>,
        ) -> Result<JoinHandle<Result<()>>> {
            self.start_with_serve_poll(SERVE_POLL, voice_activity, stop)
        }

        pub(crate) fn start_with_serve_poll(
            self,
            serve_poll: Duration,
            voice_activity: Option<Arc<VoiceActivity>>,
            stop: watch::Receiver<bool>,
        ) -> Result<JoinHandle<Result<()>>> {
            let registration =
                Registration::checked(self.declared, self.binder, self.sink.clone())?;
            let upkeep = Upkeep::alone(registration, self.sink);
            let pile = self.pile;
            let storage = self.storage;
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
                let answered = storage
                    .with_authored(|writer, rt| upkeep.borrow().other().serve_queries(writer, rt));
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
        assert!(PreparedWemmUpkeep::prepare(storage.clone(), &bad_spec).is_err());

        let multi_aliased = WemmUpkeepConfig {
            models: "25A3305015AC1B827E7856DE37DBF723/w4a4-vw4a16,11111111111111111111111111111111/w4a4-vw4a16".into(),
            copy_weights: false,
            copy_min_free_bytes: None,
            poll_interval: Duration::from_secs(60),
            max_bound: 1,
            voice_yield_quiet: DEFAULT_VOICE_YIELD_QUIET,
        };
        assert!(PreparedWemmUpkeep::prepare(storage, &multi_aliased).is_err());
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
        let prepared = PreparedWemmUpkeep::prepare(storage.clone(), &config).unwrap();
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = prepared
            .start_with_serve_poll(Duration::from_secs(5), None, stop_rx)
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

    #[cfg(feature = "wemm")]
    #[test]
    fn wemm_worker_dedicated_session_does_not_block_main_session_during_bind() {
        use faculties::{
            maintenance::{Sink, Upkeep},
            storage::{NodeId, Storage},
            wemm::{
                Backfill, Derivation, Target,
                declared::{Binder, Config, Registration},
                resident,
            },
        };
        use std::{
            ffi::OsString,
            sync::{Arc, mpsc},
            time::Instant,
        };
        use tokio::sync::watch;
        use triblespace::core::{
            budget::{Budget, Progress},
            collection::CollectionHandle,
            id::Id,
            repo::{
                SnapshotSource, StorageClose, Store, StoreRead,
                async_store::AsyncBlobStoreAcquire, pile::Pile,
            },
        };
        use triblespace_search::semantic_wemm::{WemmIdentity, WemmProfile};

        struct BlockingBinder {
            entered: Option<mpsc::SyncSender<()>>,
            release: Option<mpsc::Receiver<()>>,
        }

        impl Binder for BlockingBinder {
            type Model = WemmIdentity;

            fn bind(
                &mut self,
                identity: WemmIdentity,
                _snapshot: &(impl StoreRead + triblespace::core::repo::KeyedProofRead),
                _node: &NodeId,
            ) -> anyhow::Result<Self::Model> {
                if let Some(tx) = self.entered.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.take() {
                    let _ = rx.recv();
                }
                Ok(identity)
            }

            fn bind_legacy(
                &mut self,
                identity: WemmIdentity,
                _snapshot: &impl StoreRead,
                _subject: ed25519_dalek::VerifyingKey,
            ) -> anyhow::Result<Self::Model> {
                if let Some(tx) = self.entered.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.take() {
                    let _ = rx.recv();
                }
                Ok(identity)
            }

            fn maintain<'a, S>(
                &self,
                _model: &Self::Model,
                pile: &'a mut S,
                _target: Target,
                _backlog: usize,
                _signer: &'a impl Backfill<S>,
                _budget: Budget,
            ) -> Derivation<'a, S>
            where
                S: Store + AsyncBlobStoreAcquire + Send,
            {
                Box::pin(async move { Ok((pile.snapshot().unwrap(), Progress::Complete)) })
            }

            fn embed_text(
                &self,
                _model: &Self::Model,
                _text: &str,
            ) -> anyhow::Result<std::result::Result<Vec<f32>, String>> {
                Ok(Ok(vec![0.25, 0.5, 0.75, 1.0]))
            }

            fn embed_content(
                &self,
                _model: &Self::Model,
                _bytes: &[u8],
            ) -> anyhow::Result<std::result::Result<Vec<f32>, String>> {
                Ok(Ok(vec![0.25, 0.5, 0.75, 1.0]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("concurrent.pile");
        let key_path = dir.path().join("concurrent.key");
        let signer = triblespace::core::signing_key_file::init(&key_path).unwrap();
        std::fs::File::create(&pile_path).unwrap();
        let opened = Pile::open_as(&pile_path, signer.verifying_key()).unwrap();
        let shared_pile = faculties::storage::SharedPile::new(opened);

        let main_storage = Storage::shared_from_pile(
            pile_path.clone(),
            Some(key_path.clone()),
            shared_pile.clone(),
            signer.verifying_key(),
        );
        let wemm_storage = Storage::shared_from_pile(
            pile_path.clone(),
            Some(key_path),
            shared_pile.clone(),
            signer.verifying_key(),
        );

        let raw_collection: [u8; 32] = hex::decode(
            "a03d075c3cc31e5644b80dda054d0d59ec5b6c898cae1305143de055b0fb75e7",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let model_collection = CollectionHandle::new(raw_collection);
        let model_root = Id::from_hex("25A3305015AC1B827E7856DE37DBF723").unwrap();
        let identity = WemmIdentity {
            model_collection,
            model_root,
            kernel_profile: WemmProfile::W4a4Vw4a16.id(),
        };
        let models_spec = OsString::from(
            "a03d075c3cc31e5644b80dda054d0d59ec5b6c898cae1305143de055b0fb75e7/25A3305015AC1B827E7856DE37DBF723/w4a4-vw4a16",
        );
        let declared = Config::from_env_values(None, Some(models_spec.as_os_str()), None, || Ok(None))
            .unwrap();

        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let binder = BlockingBinder {
            entered: Some(entered_tx),
            release: Some(release_rx),
        };
        let sink: Sink = Arc::new(|_| {});
        let registration = Registration::checked(declared, binder, sink.clone()).unwrap();
        let upkeep = Upkeep::alone(registration, sink);
        let (stop_tx, stop_rx) = watch::channel(false);

        let worker_pile = pile_path.clone();
        let worker_storage = wemm_storage.clone();
        let worker = std::thread::spawn(move || {
            enabled::run_loop(
                &worker_pile,
                worker_storage,
                upkeep,
                Duration::from_secs(60),
                Duration::from_millis(20),
                None,
                Duration::ZERO,
                stop_rx,
            )
        });

        let asker_storage = main_storage.clone();
        let asker = std::thread::spawn(move || {
            resident::text_embedding(
                &asker_storage,
                identity,
                "dedicated-session-concurrency-probe",
                Duration::from_secs(10),
            )
        });

        // Wait until the WeMM worker holds its dedicated session mutex inside
        // Binder::bind (right after store.snapshot()).
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("WeMM worker must enter Binder::bind for pending query");

        // While WeMM is parked inside bind, an independent main-session snapshot
        // must complete promptly without blocking on the WeMM session mutex.
        let read_start = Instant::now();
        main_storage
            .with_store(|store, _signer, _rt| {
                let _snap = store.snapshot()?;
                Ok(())
            })
            .expect("main_storage snapshot must succeed while WeMM worker is blocked in bind");
        assert!(
            read_start.elapsed() < Duration::from_secs(1),
            "main_storage read stalled for {:?} while WeMM held its dedicated session",
            read_start.elapsed()
        );

        #[cfg(target_os = "linux")]
        {
            let canonical = std::fs::canonicalize(&pile_path).unwrap();
            let fd_count = std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| std::fs::read_link(entry.path()).ok())
                .filter(|target| *target == canonical)
                .count();
            assert_eq!(
                fd_count, 1,
                "dedicated WeMM session must borrow the single SharedPile FD (found {fd_count})"
            );
        }

        // Release bind and confirm the live query receives its embedding.
        release_tx.send(()).unwrap();
        let embedding = asker
            .join()
            .unwrap()
            .expect("resident query must receive embedding after bind completes");
        assert_eq!(embedding, vec![0.25, 0.5, 0.75, 1.0]);

        stop_tx.send_replace(true);
        worker.join().unwrap().unwrap();
        wemm_storage.close().unwrap();
        main_storage.close().unwrap();
        shared_pile.close().unwrap();
    }
}
