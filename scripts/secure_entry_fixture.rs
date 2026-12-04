//! Dummy-only scratch store, exercised through the real workspace dispatcher,
//! entry broker, authoritative Secrets fulfillment and encrypted item reader.
use anyhow::{Result, bail};
use erlkonig_core::{
    config::NodeBinding, node_store::NodeStore, secret_entry::SecretEntry,
    workspace_dispatch::WorkspaceDispatch,
};
use faculties::{
    mcp::{Bytes, Faculty},
    out::{Out, Part},
    secrets::{
        Secrets,
        request::{FieldKind, RequestedField},
    },
};
use std::{fs, path::Path, sync::mpsc};
use triblespace::{core::signing_key_file, prelude::*};

// Public fictional fixtures only. Do not change these to real credentials.
pub const TOKEN: &str = "PUBLIC-DUMMY-cloud-token";
pub const EXTRA_NAME: &str = "Project id";
pub const EXTRA_VALUE: &str = "PUBLIC-DUMMY-project-42";

pub fn run(
    root: &Path,
    bridge: SecretEntry,
    ready: mpsc::SyncSender<()>,
    expect_save: bool,
) -> Result<()> {
    // create_dir fails on an existing path, including any symlink. Every child
    // below is newly owned by this trial. No ambient app path is consulted.
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(root)?;
    let pile = root.join("synthetic.pile");
    let key = root.join("synthetic.key");
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&pile)?;
    let signer = signing_key_file::init(&key)?;
    let public = signer.verifying_key();
    let binding = NodeBinding {
        pile: pile.clone(),
        key: key.clone(),
        signer: public.to_bytes(),
    };
    let mut node = NodeStore::open(&pile, signer)?;
    let view = node.config()?;
    let id = node.create_workspace(&view, "Example workspace · Dummy only")?;
    let view = node.config()?;
    let workspace = view
        .workspace(id)?
        .ok_or_else(|| anyhow::anyhow!("fixture workspace absent"))?;
    node.close()?;
    let storage = faculties::storage::Storage::shared_local(pile.clone(), Some(key))
        .with_workspace(
            faculties::workspace::Workspace {
                id: workspace.id,
                anchor: workspace.anchor,
                label: workspace.label.clone(),
                routes: workspace.routes.clone(),
            },
            public,
        );
    let secrets = Secrets::with_storage(storage.clone());
    let recipient = genid().id;
    let request = secrets.request_declare(
        "Cloud API access",
        "Connect the example hosting account.",
        genid().id,
        recipient,
        &[
            RequestedField {
                name: "API token",
                kind: FieldKind::CustomSecret,
                required: true,
            },
            RequestedField {
                name: "Project URL",
                kind: FieldKind::Url,
                required: false,
            },
        ],
    )?;
    let pending = secrets.requests_pending(recipient)?;
    if pending.len() != 1 || pending[0].id != request {
        bail!("fixture pending request missing");
    }
    let dispatch =
        WorkspaceDispatch::new(binding, move || Ok(view.clone()))?.with_secret_entry(bridge);
    let before = fs::read(&pile)?;
    ready
        .send(())
        .map_err(|_| anyhow::anyhow!("trial UI stopped"))?;
    let args = serde_json::json!({"workspace": format!("{:X}", workspace.id), "request": format!("{request:X}")});
    let mut response = String::new();
    let call = dispatch.call(
        "secrets_fill_request_local",
        Bytes::from(serde_json::to_vec(&args)?),
        &mut Out::new(&mut |part| {
            if let Part::Text { text } = part {
                response.push_str(&text);
            }
            Ok(())
        }),
    );
    // Close the request owner even if the operation failed. Never log its error
    // chain, response, arbitrary field names or plaintext values.
    let close = dispatch.close();
    call?;
    close?;
    if response.contains(TOKEN) || response.contains(EXTRA_VALUE) || response.contains(EXTRA_NAME) {
        bail!("local value escaped through response");
    }
    let result: serde_json::Value = serde_json::from_str(&response)?;
    let form = secrets.request_form(request)?;
    if !expect_save {
        if result["status"] != "cancelled"
            || !form.fulfilled_by.is_empty()
            || form.declined
            || !secrets.list_items()?.is_empty()
            || fs::read(&pile)? != before
        {
            bail!("Cancel changed the scratch vault");
        }
        if secrets.requests_pending(recipient)?.len() != 1 {
            bail!("dismissed request no longer pending");
        }
    } else {
        use faculties::secrets::{item::PrivateText, schema::*};
        if result["status"] != "saved" || form.fulfilled_by.len() != 1 {
            bail!("fixture save missing");
        }
        let items = secrets.list_items()?;
        if items.len() != 1 || items[0].id != form.fulfilled_by[0] {
            bail!("fixture item mismatch");
        }
        let item = &items[0];
        let facts = secrets.open_item_body(item.id, item.body)?;
        let mut fields: Vec<_> = find!((ordinal: u64, concealed: bool, role: Id, name: PrivateText, value: PrivateText),
            pattern!(&facts, [{field_ordinal: ?ordinal, field_concealed: ?concealed, field_role: ?role,
                private_name: ?name, field_text: ?value}])).collect();
        fields.sort_by_key(|field| field.0);
        if fields.len() != 2 {
            bail!("expected token and one added field; leave the URL empty");
        }
        for (field, (name, value, concealed)) in fields
            .iter()
            .zip([("API token", TOKEN, true), (EXTRA_NAME, EXTRA_VALUE, false)])
        {
            let saved_name = secrets.open_item_child(item.id, item.body, field.3)?;
            let saved_value = secrets.open_item_child(item.id, item.body, field.4)?;
            if field.1 != concealed
                || field.2 != ROLE_CUSTOM
                || &*saved_name.bytes != name.as_bytes()
                || &*saved_value.bytes != value.as_bytes()
            {
                bail!("fixture encrypted field readback differs");
            }
        }
        if form.fields.len() != 2 || !secrets.requests_pending(recipient)?.is_empty() {
            bail!("fixture request status differs");
        }
        let after = fs::read(&pile)?;
        for value in [TOKEN, EXTRA_VALUE] {
            if after
                .windows(value.len())
                .any(|bytes| bytes == value.as_bytes())
            {
                bail!("plaintext found in fixture pile");
            }
        }
        let retry = secrets.request_fulfil(request, &[], &[], &[], None)?;
        if !retry.reused || retry.items != form.fulfilled_by || fs::read(&pile)? != after {
            bail!("retry changed fixture");
        }
    }
    // The test retains only its encrypted scratch artifact, never an exported
    // plaintext file. Root owns removal after the native run has closed.
    storage.close()?;
    Ok(())
}
