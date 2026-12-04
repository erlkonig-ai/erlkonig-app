//! Fictional, process-local native form. No Runtime, node, keychain, listener,
//! live configuration or vault is opened. Do not enter real credentials.

#[cfg(target_os = "macos")]
#[path = "../crates/erlkonig-mac/src/entry_form.rs"]
mod entry_form;
#[cfg(target_os = "macos")]
#[path = "../crates/erlkonig-mac/src/protected_access.rs"]
mod protected_access;

#[cfg(target_os = "macos")]
fn main() {
    use entry_form::{Field, Form};
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use std::sync::{Arc, atomic::AtomicBool};

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 1 || args[0] != "--preview" {
        println!(
            "secure-entry-trial --preview\nFictional local form only. Use dummy values. Save discards them; no vault is opened."
        );
        return;
    }
    let mtm = MainThreadMarker::new().expect("main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.finishLaunching();
    let result = entry_form::show(
        mtm,
        Form {
            title: "Cloud API access",
            purpose: "Connect the example hosting account.",
            destination: "Example workspace · Encrypted vault · Preview only",
            destination_detail: "Fictional preview. No workspace or vault is opened. Use invented values only.",
            fields: vec![
                Field {
                    name: "API token".into(),
                    kind: "Secret".into(),
                    concealed: true,
                    required: true,
                },
                Field {
                    name: "Project URL".into(),
                    kind: "URL".into(),
                    concealed: false,
                    required: false,
                },
            ],
            allow_add: true,
        },
        || false,
        &Arc::new(AtomicBool::new(false)),
    );
    // Never log values or user-added field names, including on failure.
    let saved = result.is_some();
    drop(result);
    println!(
        "{{\"phase\":\"fictional_preview_closed\",\"save_selected\":{saved},\"persisted\":false}}"
    );
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("This native preview runs only on macOS.");
    std::process::exit(1);
}
