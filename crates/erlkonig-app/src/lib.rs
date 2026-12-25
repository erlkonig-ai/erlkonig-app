//! The platform-neutral Erlkonig app, shared by the `erlkonig-mac` and
//! `erlkonig-linux` binaries (both installed as `erlkonig`).
//!
//! The main-thread menu owns the complete native service lifetime. Quit stops
//! the HTTP listener and joins workers. `mcp-stdio` is a client-owned transport
//! to that existing owner; it never enters the menu or starts native services.

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod app;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native_menu;

pub use erlkonig_crown as crown;
pub mod faculties_browser;
pub mod gui_startup;
pub mod secret_entry_window;

/// The command-line verbs: the node CLI and the `mcp-stdio` transport. Each
/// binary calls this whenever it is started with arguments, before any shell.
/// Returns `Ok(false)` when a command already wrote its refusal report and
/// wants exit status 1 without an extra transport error line.
pub fn transport_command(args: &[std::ffi::OsString]) -> Result<bool, String> {
    if args.first().is_some_and(|arg| arg == "erp") {
        faculties_erp::cli::run_from(args.iter().cloned())
            .map_err(|error| format!("{error:#}"))?;
        return Ok(true);
    }
    if args.first().is_some_and(|arg| arg == "zooid") {
        erlkonig_core::runtime::run_zooid_command(args)
            .map_err(|error| format!("{error:#}"))?;
        return Ok(true);
    }
    if args.first().is_some_and(|arg| arg == "alarm") {
        erlkonig_core::runtime::run_alarm_command(args)
            .map_err(|error| format!("{error:#}"))?;
        return Ok(true);
    }
    if args.first().is_some_and(|arg| arg == "body") {
        erlkonig_core::runtime::run_body_command(args)
            .map_err(|error| format!("{error:#}"))?;
        return Ok(true);
    }
    if args.first().is_some_and(|arg| arg == "cutover") {
        return erlkonig_core::config_projection::command(&args[1..])
            .map_err(|error| format!("{error:#}"));
    }
    if args.first().is_some_and(|arg| arg == "rust-kit") {
        erlkonig_core::rust_faculty::run_rust_kit_command(args[1..].iter().cloned())
            .map_err(|error| format!("{error:#}"))?;
        return Ok(true);
    }
    if args.first().is_some_and(|arg| arg == "update") {
        erlkonig_core::self_update::run_update_command(args[1..].iter().cloned())
            .map_err(|error| format!("{error:#}"))?;
        return Ok(true);
    }
    if erlkonig_core::node_cli::run(args).map_err(|error| format!("{error:#}"))? {
        return Ok(true);
    }
    if args.first().is_some_and(|arg| arg == "delivery-bind") {
        erlkonig_core::runtime::bind_delivery_command(&args[1..])
            .map_err(|error| format!("{error:#}"))?;
        return Ok(true);
    }
    if args.first().is_some_and(|arg| arg == "delivery-reconcile") {
        erlkonig_core::runtime::reconcile_delivery_command(&args[1..])
            .map_err(|error| format!("{error:#}"))?;
        return Ok(true);
    }
    if let Some(success) = erlkonig_core::transport::client_cli::try_run(args)
        .map_err(|error| format!("{error:#}"))?
    {
        return Ok(success);
    }
    erlkonig_core::transport::stdio_command(args)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::transport_command;
    use std::ffi::OsString;

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn update_dispatches_help_and_unknown_subcommand() {
        assert_eq!(transport_command(&args(&["update", "--help"])), Ok(true));
        let err = transport_command(&args(&["update", "bogus"])).unwrap_err();
        assert!(err.contains("unknown update command"), "{err}");
    }

    #[test]
    fn cutover_dispatches_help_and_unknown_subcommand() {
        assert_eq!(transport_command(&args(&["cutover", "--help"])), Ok(true));
        let err = transport_command(&args(&["cutover", "bogus"])).unwrap_err();
        assert!(err.contains("unknown cutover command"), "{err}");
    }

    #[test]
    fn alarm_dispatches_without_mcp_stdio_fallback() {
        assert_eq!(
            transport_command(&args(&["alarm", "--pile", "/tmp/unused.pile"])),
            Ok(true)
        );
    }

    #[test]
    fn body_dispatches_and_stays_disabled_until_configured() {
        assert_eq!(transport_command(&args(&["body"])), Ok(true));
        // Use explicit empty env lookup so ambient REACHY_MOTION/SOMA_URL/REACHY_DAEMON
        // in a developer shell can never point this negative test at a real controller.
        let err = erlkonig_core::runtime::run_body_command_with_env(&args(&["body", "pose"]), |_| {
            None
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("disabled until configured"), "{err:#}");
    }
}

mod update_notice;

#[cfg(test)]
mod transport_command_tests {
    use super::*;
    use std::ffi::OsString;

    fn os(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn transport_command_routes_client_help_and_errors_without_mcp_stdio_fallback() {
        assert_eq!(transport_command(&os(&["call", "--help"])), Ok(true));
        assert_eq!(transport_command(&os(&["tools", "--help"])), Ok(true));
        assert_eq!(transport_command(&os(&["workspaces", "--help"])), Ok(true));

        let err = transport_command(&os(&["tools", "list", "--data-dir", "/tmp/nonexistent"]))
            .unwrap_err();
        assert!(err.contains("require --url"), "{err}");
        assert!(!err.contains("mcp-stdio"), "{err}");

        let err = transport_command(&os(&["call", "goals_list", "--unknown", "x"])).unwrap_err();
        assert!(err.contains("unknown option"), "{err}");
        assert!(!err.contains("mcp-stdio"), "{err}");
    }
}
