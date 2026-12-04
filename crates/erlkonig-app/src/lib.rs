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

/// The command-line verbs: the node CLI and the `mcp-stdio` transport. Each
/// binary calls this whenever it is started with arguments, before any shell.
pub fn transport_command(args: &[std::ffi::OsString]) -> Result<(), String> {
    if args.first().is_some_and(|arg| arg == "erp") {
        return faculties_erp::cli::run_from(args.iter().cloned())
            .map_err(|error| format!("{error:#}"));
    }
    if erlkonig_core::node_cli::run(args).map_err(|error| format!("{error:#}"))? {
        return Ok(());
    }
    let usage = "usage: erlkonig mcp-stdio --data-dir ABSOLUTE_PATH --url http://127.0.0.1:PORT/ [--delivery-credential-file PRIVATE_ABSOLUTE_PATH]";
    if !matches!(args.len(), 5 | 7) || args[0] != "mcp-stdio" || args[1] != "--data-dir" || args[3] != "--url"
        || (args.len() == 7 && args[5] != "--delivery-credential-file") {
        return Err(usage.into());
    }
    let dir = std::path::PathBuf::from(&args[2]);
    if !dir.is_absolute() {
        return Err(usage.into());
    }
    let url = args[4].to_str().ok_or(usage)?;
    if args.len() == 7 {
        let credential = std::path::PathBuf::from(&args[6]);
        if !credential.is_absolute() { return Err(usage.into()); }
        return erlkonig_core::transport::channel::stdio(&erlkonig_core::paths::Layout::new(dir), url, &credential)
            .map_err(|error| error.to_string());
    }
    erlkonig_core::transport::stdio(&erlkonig_core::paths::Layout::new(dir), url)
        .map_err(|error| error.to_string())
}

mod update_notice;
