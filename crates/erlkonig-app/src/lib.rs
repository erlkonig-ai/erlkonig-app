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
pub fn transport_command(args: &[std::ffi::OsString]) -> Result<(), String> {
    if args.first().is_some_and(|arg| arg == "erp") {
        return faculties_erp::cli::run_from(args.iter().cloned())
            .map_err(|error| format!("{error:#}"));
    }
    if args.first().is_some_and(|arg| arg == "zooid") {
        return erlkonig_core::runtime::run_zooid_command(args)
            .map_err(|error| format!("{error:#}"));
    }
    if erlkonig_core::node_cli::run(args).map_err(|error| format!("{error:#}"))? {
        return Ok(());
    }
    if args.first().is_some_and(|arg| arg == "delivery-bind") {
        return erlkonig_core::runtime::bind_delivery_command(&args[1..]).map_err(|error| format!("{error:#}"));
    }
    erlkonig_core::transport::stdio_command(args)
}

mod update_notice;
