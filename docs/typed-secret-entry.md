# Native secret entry

The app's `secrets_fill_request_local` tool takes an exact workspace ID and an
existing request ID. It loads the public `Secrets::request_form` from that
workspace's Secrets collection. The form shows the requested fields in their
stored order. The person can add named Text or Secret rows and remove those rows.
All rows go into one encrypted structured item.

The native UI owns only presentation metadata and temporary input controls. The
worker owns the selected workspace and calls the faculty's atomic
`Secrets::request_fulfil` with the field IDs the form showed. It returns item IDs
and status only. Cancel, shutdown and entry expiry leave the request
pending. No grant is created. The app does not infer a named person's identity
from local typing; fulfillment's optional `by` is omitted.

Existing `secrets_enter_local` login and raw-secret calls retain their formats.
A raw secret is still exact UTF-8 bytes. A login still has username and password
fields. Their existing optional passphrase protection remains separate from the
new request form. Typed request fulfillment currently uses the ordinary encrypted
vault; the form does not offer protection that its faculty save API cannot honor.

The destination line names the selected workspace and vault. Its native tooltip
contains the exact workspace, Secrets collection and request IDs. Additional
labels and values stay private inside the item. Field concealment is display
metadata, not a different encryption policy: both Text and Secret values encrypt.

## Native build and fictional preview

Use the source closure supplied with the app revision, including the matching
Faculties request API. On a Mac:

```sh
cargo build --locked -p erlkonig-mac --example secure-entry-trial
cargo test --locked -p erlkonig-core --lib typed_request_ -- --nocapture
```

The two `typed_request_` tests exercise the real app dispatch, broker and faculty
storage with dummy values. They check saved names/types/values by decrypting them
inside the test, same-item additions, repeat-call idempotence, wrong-workspace
refusal and byte-identical cancellation. They do not prove native keyboard or
layout behavior.

```sh
./target/debug/examples/secure-entry-trial --preview
```

This opens a fictional form with an API token and project URL. It has no store,
key, Runtime, listener, configuration or keychain. Save drops the entered buffers.
The output is only a static phase name and a boolean. Screenshots of this mode
must use fictional content only. This is the actual AppKit form, not a separate
visual mockup.

## Native broker, saved readback and cancellation

Create a private temporary parent directory. Each trial root must be a **new,
nonexistent** child beneath it. Never select a production path. The trial refuses
an existing root. It creates a new scratch key, pile and workspace there and does
not load the ordinary app or start its listener. The main thread presents the real
broker prompt while a worker runs the ordinary app dispatcher.

```sh
trial_parent=$(mktemp -d)
./target/debug/examples/secure-entry-trial --interactive-save "$trial_parent/save"
./target/debug/examples/secure-entry-trial --interactive-cancel "$trial_parent/cancel"
```

For the Save trial:

1. Check that the caret starts in **API token**, a masked field.
2. Paste the public dummy `PUBLIC-DUMMY-cloud-token` using **Cmd-V**. Do not copy
   or inspect the user's real system clipboard. A native automation harness may
   use its own process-private test pasteboard. This trial itself never reads or
   changes a pasteboard.
3. Leave **Project URL** empty. Click **Add field**. Name it `Project id`, select
   **Text**, and enter `PUBLIC-DUMMY-project-42`.
4. Add a second extra row, then remove that row. Check that the token and first
   extra row still have their values. Tab and Shift-Tab should follow the visible
   controls. Use Return to Save.
5. The trial verifies that the one saved item decrypts to the token and the one
   surviving Text field, in order, and that no plaintext value occurs in its pile.
   It also verifies that another fulfillment call returns the same item without
   appending. It prints only `native_broker_save_readback_or_cancel` and `pass`.

For the Cancel trial, enter invented values, add a row, and click Cancel. The
trial verifies that the pile bytes have not changed, no item exists, and the same
request is still pending. Repeat with the visible Cancel button if desired.

A native test runner must record separately whether it actually exercised Cmd-V,
initial focus, row addition/removal and the Save and Cancel actions. A passing persistence check
alone does not establish those UI actions. Right-click Paste would not qualify
Cmd-V. The fictional preview alone does not qualify save or cancellation.

Only dummy encrypted scratch artifacts remain. Remove them after the process has
exited and the evidence is recorded. Do not publish a real key, pile, value,
clipboard, password or screenshot. AppKit's field-editor copies are not guaranteed
to be erased by clearing controls; owned Rust input buffers are zeroizing.

## Validation ownership

Source editing and inspection happen on the CPU-only lane. Native compilation and
execution belong to the Mac integrator. A source commit is not a native pass and
is not an installation or release. The unchanged app Cargo.lock SHA-256 is
`f4403a96f3dcc6b82c9726722930d305aa6bb79cbac0c89fcb1542773821d665`.
