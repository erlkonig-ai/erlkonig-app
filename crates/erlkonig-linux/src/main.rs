//! erlkonig-linux: the Erlkonig tray app on Linux, installed as `erlkonig`.
//!
//! The main-thread event loop owns the complete native service lifetime. Quit
//! stops the HTTP listener and joins workers. `mcp-stdio` is a client-owned
//! transport to that existing owner; it never enters the shell or starts
//! native services.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
mod assistive;

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if (args.len() == 2 && args[0] == "gui" && args[1] == "--help")
        || (args.len() == 1 && args[0] == "--help")
    {
        println!("{}", erlkonig_app::gui_startup::HELP);
        if args.len() == 2 {
            return;
        }
    }
    let startup = match erlkonig_app::gui_startup::GuiStartup::parse(&args) {
        Ok(startup) => startup,
        Err(error) => {
            eprintln!("Erlkonig GUI: {error}");
            std::process::exit(1);
        }
    };
    if let Some(startup) = startup {
        erlkonig_core::logging::init_owner_tracing();
        linux::main(startup);
    } else {
        match erlkonig_app::transport_command(&args) {
            Ok(true) => {}
            Ok(false) => std::process::exit(1),
            Err(error) => {
                eprintln!("Erlkonig transport: {error}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("erlkonig-linux: this binary is built only on Linux");
    std::process::exit(1);
}
