//! Fictional, process-local native form. No Runtime, node, keychain, listener,
//! live configuration or vault is opened. Do not enter real credentials.

#[cfg(target_os = "macos")]
#[path = "../crates/erlkonig-mac/src/entry_form.rs"]
mod entry_form;
#[cfg(target_os = "macos")]
#[path = "../crates/erlkonig-mac/src/protected_access.rs"]
mod protected_access;

#[cfg(target_os = "macos")]
mod secure_entry_fixture;

#[cfg(target_os = "macos")]
fn main() {
    use entry_form::{Field, Form};
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use std::sync::{Arc, atomic::AtomicBool};

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let preview = args.len() == 1 && args[0] == "--preview";
    let interactive =
        args.len() == 2 && (args[0] == "--interactive-save" || args[0] == "--interactive-cancel");
    if !preview && !interactive {
        println!(
            "secure-entry-trial --preview | --interactive-save NEW_ROOT | --interactive-cancel NEW_ROOT\nUse dummy values only. Save trial: paste PUBLIC-DUMMY-cloud-token into API token; leave Project URL empty; add a Text field named Project id with PUBLIC-DUMMY-project-42. Add and remove another row before Save. Cancel trial: enter invented values, then Escape. NEW_ROOT must not exist."
        );
        return;
    }
    let mtm = MainThreadMarker::new().expect("main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.finishLaunching();
    if interactive {
        use erlkonig_core::secret_entry::SecretEntry;
        use std::{
            sync::mpsc,
            time::{Duration, Instant},
        };
        let root = std::path::PathBuf::from(&args[1]);
        let expect_save = args[0] == "--interactive-save";
        let bridge = SecretEntry::default();
        let worker_bridge = bridge.clone();
        let (ready, receiver) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            secure_entry_fixture::run(&root, worker_bridge, ready, expect_save)
        });
        // Metadata/store setup occurs off the UI thread; no model ever receives
        // values. No normal application Runtime or listener is constructed.
        let opened = receiver.recv_timeout(Duration::from_secs(60)).is_ok();
        let deadline = Instant::now() + Duration::from_secs(10);
        let prompt = if opened {
            loop {
                if let Some(prompt) = bridge.take_prompt() {
                    break Some(prompt);
                }
                if Instant::now() >= deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            None
        };
        if let Some(prompt) = prompt {
            let answer = entry_form::enter(mtm, &prompt, &Arc::new(AtomicBool::new(false)));
            prompt.answer(answer);
        } else {
            bridge.close();
        }
        let passed = matches!(worker.join(), Ok(Ok(())));
        bridge.close();
        println!("{{\"phase\":\"native_broker_save_readback_or_cancel\",\"pass\":{passed}}}");
        if !passed {
            std::process::exit(1);
        }
        return;
    }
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
