use anyhow::{Result, anyhow};
use erlkonig_core::{
    local_import::ImportAnswer,
    paths::Layout,
    pile_upgrade::StartupControl,
    protected_access,
    runtime::{PlacementExecutor, Runtime},
    secret_entry::EntryAnswer,
};
#[cfg(not(target_os = "linux"))]
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    iterator::Signals,
};
use std::{path::PathBuf, sync::Arc, thread, time::Duration};

#[allow(clippy::too_many_arguments)]
pub fn run(
    layout: &Layout,
    zooids: Option<crate::command::Zooids>,
    wemm: Option<erlkonig_core::runtime::WemmUpkeepConfig>,
    tier1_watcher_socket: Option<PathBuf>,
    immune_tier2_config: Option<PathBuf>,
    models_collection: Option<erlkonig_core::pile_upgrade::ModelsCollectionHandle>,
    discord_live_config: Option<PathBuf>,
    room_hearing_config: Option<PathBuf>,
    gaze_reflex_config: Option<PathBuf>,
    periodic_tools_config: Option<PathBuf>,
    excluded_builtins: erlkonig_core::workspace_dispatch::BuiltinExclusions,
    rust_kits_dir: Option<PathBuf>,
    rustc_analyzer: Option<erlkonig_core::code_analyze::RustcAnalyzerConfig>,
) -> Result<()> {
    erlkonig_core::logging::init_owner_tracing();
    let mut control = StartupControl::new(false).with_excluded_builtin_tools(excluded_builtins);
    if let Some(dir) = rust_kits_dir {
        control = control.with_rust_kits_dir(dir);
    }
    if let Some(analyzer) = rustc_analyzer {
        control = control.with_rustc_analyzer(analyzer);
    }
    if let Some(root) = models_collection {
        control = control.with_models_collection(root);
    }
    if let Some(path) = room_hearing_config {
        control = control.with_room_hearing(erlkonig_core::runtime::RoomHearingConfig::from_json_file(&path)?);
    }
    if let Some(path) = gaze_reflex_config {
        control = control.with_gaze_reflex(erlkonig_core::runtime::GazeReflexConfig::from_json_file(&path)?);
    }
    if let Some(path) = discord_live_config {
        let cfg = erlkonig_core::runtime::DiscordLiveConfig::from_json_file(&path)?;
        control = control.with_discord_live(cfg);
    }
    if let Some(path) = periodic_tools_config {
        let cfg = erlkonig_core::runtime::PeriodicToolsConfig::from_json_file(&path)?;
        control = control.with_periodic_tools(cfg);
    }
    if let Some(path) = immune_tier2_config {
        let cfg = erlkonig_core::runtime::ImmuneTier2Config::from_json_file(&path)?;
        control = control.with_immune_tier2(cfg);
    }
    if let Some(socket_path) = tier1_watcher_socket {
        #[cfg(not(unix))]
        {
            let _ = socket_path;
            anyhow::bail!("--tier1-watcher-socket is only supported on Unix platforms");
        }
        #[cfg(unix)]
        {
            let watcher = Arc::new(erlkonig_core::tool_gate::UnixSocketTier1Watcher::new(
                socket_path,
            ));
            control = control.with_tool_gate(erlkonig_core::tool_gate::ToolBoundaryGate::with_watcher(
                watcher,
            ));
        }
    }
    if let Some(wemm) = wemm {
        #[cfg(not(feature = "wemm"))]
        {
            let _ = wemm;
            anyhow::bail!("this build has no wemm support");
        }
        #[cfg(feature = "wemm")]
        {
            control = control.with_wemm_upkeep(wemm);
        }
    }
    if let Some(zooids) = zooids {
        let executor = PlacementExecutor::from_local_account(
            &zooids.workspace,
            zooids.workdir,
            &zooids.provider,
        )?
        .with_extra_mcp_workspaces(zooids.extra_mcp_workspaces);
        #[cfg(all(any(feature = "embedded-mini", feature = "embedded-nano"), target_os = "linux"))]
        if let Some(path) = zooids.local_mind {
            control = control.with_local_mind(path)?;
        }
        #[cfg(not(all(any(feature = "embedded-mini", feature = "embedded-nano"), target_os = "linux")))]
        anyhow::ensure!(zooids.local_mind.is_none(), "this build has no embedded local-mind support");
        control = control.with_placement_executor(executor);
    }
    // Install cancellation before startup, including storage inspection.
    serve_until_signal(layout, control)
}

#[cfg(target_os = "linux")]
mod linux_stop {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn request(_: libc::c_int) {
        REQUESTED.store(true, Ordering::Relaxed);
    }

    pub(super) fn requested() -> bool {
        REQUESTED.load(Ordering::Relaxed)
    }

    // CUDA 13 NVRTC temporarily owns INT and TERM during compilation and
    // restores the saved pointers via signal(2), dropping SA_SIGINFO. A
    // three-argument handler can then abort on ordinary shutdown. USR1
    // stays available to the service manager even inside compilation.
    pub(super) fn install() -> std::io::Result<()> {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGUSR1] {
            // SAFETY: this foreground CLI owns these dispositions until exit.
            // The one-argument handler only stores to a static lock-free flag.
            let previous =
                unsafe { libc::signal(signal, request as *const () as libc::sighandler_t) };
            if previous == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn serve_until_signal(layout: &Layout, control: StartupControl) -> Result<()> {
    linux_stop::install()?;
    let cancellation = control.clone();
    let listener = thread::Builder::new()
        .name("erlkonig-cli-signals".into())
        .spawn(move || {
            while !cancellation.is_cancelled() {
                if linux_stop::requested() {
                    cancellation.cancel();
                    break;
                }
                thread::park_timeout(Duration::from_millis(50));
            }
        })?;
    let result = own(layout, &control);
    control.cancel();
    listener.thread().unpark();
    let joined = listener
        .join()
        .map_err(|_| anyhow!("signal listener panicked"));
    result.and(joined)
}

#[cfg(not(target_os = "linux"))]
fn serve_until_signal(layout: &Layout, control: StartupControl) -> Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM])?;
    let handle = signals.handle();
    let cancellation = control.clone();
    let listener = thread::Builder::new()
        .name("erlkonig-cli-signals".into())
        .spawn(move || {
            if signals.forever().next().is_some() {
                cancellation.cancel();
            }
        })?;
    // Install cancellation before startup. Runtime owns inspection/conversion
    // under its existing lock, and retains the same controlled startup path.
    let result = own(layout, &control);
    handle.close();
    let joined = listener
        .join()
        .map_err(|_| anyhow!("signal listener panicked"));
    result.and(joined)
}

fn own(layout: &Layout, control: &StartupControl) -> Result<()> {
    // Keep any process-wide CUDA device pool guard on this foreground owner
    // thread across Runtime::start_controlled through runtime.finish() (and any
    // early error teardown), installed before WeMM, Discord voice/hearing, or
    // placement constructs the first CUDA client.
    #[cfg(all(any(feature = "embedded-mini", feature = "embedded-nano"), target_os = "linux"))]
    let _cuda_guard = control.install_process_cuda_guard()?;
    let mut runtime = Runtime::start_controlled(layout, control)?;
    let status = runtime.status();
    eprintln!("Erlkonig is running in the foreground. Stop with Ctrl-C or SIGTERM.");
    if let Some(url) = status.mcp_url {
        eprintln!("Local endpoint: {url}");
    }
    for warning in status.warnings {
        eprintln!("{warning}");
    }
    while !control.is_cancelled() && !runtime.is_finished() {
        answer_unavailable(&runtime);
        thread::sleep(Duration::from_millis(50));
    }
    // Explicit finish closes prompt bridges, drains HTTP, joins native workers
    // and closes the pile before releasing the existing owner lock. No forced
    // timeout or second owner is introduced by this shell.
    runtime.finish()
}

fn answer_unavailable(runtime: &Runtime) {
    if let Some(prompt) = runtime.take_secret_prompt() {
        prompt.answer(EntryAnswer::Unavailable);
    }
    if let Some(prompt) = runtime.take_import_prompt() {
        prompt.answer(ImportAnswer::Unavailable);
    }
    if let Some(prompt) = runtime.take_protected_prompt() {
        prompt.answer(protected_access::unavailable());
    }
}
