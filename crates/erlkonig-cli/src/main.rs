//! Explicit foreground ownership and one-shot clients. No implicit service.
mod command;
mod serve;

use anyhow::{Result, bail};
use erlkonig_core::{
    paths::{self, Layout},
    transport::client_cli,
};

fn main() -> std::process::ExitCode {
    match run() {
        Ok(true) => std::process::ExitCode::SUCCESS,
        Ok(false) => std::process::ExitCode::FAILURE,
        Err(error) => {
            eprintln!("erlkonig: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<bool> {
    let mut argv = std::env::args_os().skip(1).peekable();
    if argv.peek().is_some_and(|arg| arg == "erp") {
        faculties_erp::cli::run_from(argv)?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "zooid") {
        erlkonig_core::runtime::run_zooid_command(&argv.collect::<Vec<_>>())?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "alarm") {
        erlkonig_core::runtime::run_alarm_command(&argv.collect::<Vec<_>>())?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "body") {
        erlkonig_core::runtime::run_body_command(&argv.collect::<Vec<_>>())?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "discord-live") {
        erlkonig_core::runtime::run_discord_live_command(argv.skip(1))?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "rust-kit") {
        erlkonig_core::rust_faculty::run_rust_kit_command(argv.skip(1))?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "update") {
        erlkonig_core::self_update::run_update_command(argv.skip(1))?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "mcp-stdio") {
        erlkonig_core::transport::stdio_command(&argv.collect::<Vec<_>>())
            .map_err(anyhow::Error::msg)?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "cutover") {
        // An operator command on a stopped node: no owner, URL or service.
        return erlkonig_core::config_projection::command(&argv.skip(1).collect::<Vec<_>>());
    }
    if argv.peek().is_some_and(|arg| arg == "delivery-bind") {
        erlkonig_core::runtime::bind_delivery_command(&argv.skip(1).collect::<Vec<_>>())?;
        return Ok(true);
    }
    if argv.peek().is_some_and(|arg| arg == "delivery-reconcile") {
        erlkonig_core::runtime::reconcile_delivery_command(&argv.skip(1).collect::<Vec<_>>())?;
        return Ok(true);
    }
    let args = command::parse(argv)?;
    match args.command {
        command::Command::Help => {
            println!("{}", command::HELP);
            Ok(true)
        }
        command::Command::Version => {
            println!("erlkonig {}", env!("CARGO_PKG_VERSION"));
            Ok(true)
        }
        command::Command::Client(client) => client_cli::run_parsed(&client),
        command::Command::Serve => {
            let dir = args
                .data_dir
                .clone()
                .map(Ok)
                .unwrap_or_else(paths::default_data_dir)?;
            if !dir.is_absolute() {
                bail!("--data-dir must be an absolute path");
            }
            serve::run(
                &Layout::application(dir)?,
                args.zooids,
                args.wemm,
                args.tier1_watcher_socket,
                args.immune_tier2_config,
                args.models_collection,
                args.discord_live_config,
                args.room_hearing_config,
                args.gaze_reflex_config,
                args.periodic_tools_config,
                args.excluded_builtins,
                args.rust_kits_dir,
                args.rustc_analyzer,
            )?;
            Ok(true)
        }
    }
}
