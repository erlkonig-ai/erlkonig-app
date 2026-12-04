//! One ephemeral local-entry rendezvous. No values enter MCP arguments, and
//! the UI receives presentation metadata, never a store/key or write handle.

use anyhow::{Result, bail};
pub use faculties::secrets::request::FieldKind;
use serde::Deserialize;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    #[default]
    Login,
    Secret,
}

#[derive(Clone, Debug)]
pub struct EntryRequest {
    pub workspace: String,
    pub workspace_label: String,
    pub service: String,
    pub name: String,
    pub kind: EntryKind,
    pub protected: bool,
    /// Metadata from the selected Secrets collection, never a schema supplied
    /// by the tool caller. Legacy raw/login requests leave this absent.
    pub form: Option<faculties::secrets::RequestForm>,
}

/// Deliberately neither Debug nor Clone. AppKit may retain its own copies;
/// owned Rust buffers are cleared on drop, without promising total erasure.
pub struct EntryValue {
    username: Option<Zeroizing<String>>,
    value: Zeroizing<String>,
    protection: Option<Zeroizing<String>>,
}

/// Borrow the zeroizing UI buffers only for the admitted write. Login fields
/// stay separate; generic secrets retain their exact UTF-8 bytes.
pub(crate) enum EntryInput<'a> {
    Login {
        username: &'a str,
        password: &'a str,
    },
    Secret(&'a [u8]),
}

impl EntryValue {
    pub fn login(username: Zeroizing<String>, password: Zeroizing<String>) -> Self {
        Self {
            username: Some(username),
            value: password,
            protection: None,
        }
    }

    pub fn secret(value: Zeroizing<String>) -> Self {
        Self {
            username: None,
            value,
            protection: None,
        }
    }

    pub fn with_protection(mut self, password: Zeroizing<String>) -> Self {
        self.protection = Some(password);
        self
    }

    pub(crate) fn protection(&self) -> Option<faculties::secrets::protected::Protection<'_>> {
        self.protection
            .as_ref()
            .map(|password| faculties::secrets::protected::Protection {
                password: password.as_bytes(),
                device: None,
            })
    }

    pub(crate) fn input(&self, kind: EntryKind) -> Result<EntryInput<'_>> {
        match (kind, self.username.as_ref()) {
            (EntryKind::Login, Some(username)) => {
                // Validate before either native authoring operation. An invalid
                // local Save must not publish any secret or item version.
                if username.is_empty() || self.value.is_empty() {
                    bail!(
                        "Local login entry requires both username and password. No secret was saved. Request a new local entry and fill both fields."
                    );
                }
                Ok(EntryInput::Login {
                    username,
                    password: &self.value,
                })
            }
            (EntryKind::Secret, None) => {
                if self.value.is_empty() {
                    bail!(
                        "Local secret entry requires a nonempty value. No secret was saved. Request a new local entry."
                    );
                }
                Ok(EntryInput::Secret(self.value.as_bytes()))
            }
            _ => bail!("local entry kind mismatch; no secret was saved"),
        }
    }
}

/// Owned local buffers only; no Debug, Clone or serialization.
pub struct RequestedValue {
    pub field: triblespace::core::id::Id,
    pub value: Zeroizing<String>,
}

pub struct AddedValue {
    pub name: Zeroizing<String>,
    pub kind: faculties::secrets::request::FieldKind,
    pub value: Zeroizing<String>,
}

pub struct FormValue {
    pub requested: Vec<RequestedValue>,
    pub added: Vec<AddedValue>,
}

impl FormValue {
    /// Save through the authoritative faculty operation. The UI never obtains
    /// storage authority, and none of these borrowed values becomes a tool result.
    pub fn save(
        self,
        secrets: &faculties::secrets::Secrets,
        displayed: &faculties::secrets::RequestForm,
    ) -> Result<faculties::secrets::storage::Fulfilment> {
        let current = secrets.request_form(displayed.id)?;
        if !current.fulfilled_by.is_empty() {
            // Ask the authoritative operation for its idempotent result. This
            // never substitutes a new item for the already fulfilled request.
            return secrets.request_fulfil(displayed.id, &[], &[], &[], None);
        }
        if &current != displayed {
            bail!("The request changed while its form was open. Reopen it before saving.");
        }
        let requested: Vec<_> = self
            .requested
            .iter()
            .map(|value| faculties::secrets::request::ProvidedValue {
                field: value.field,
                value: &value.value,
            })
            .collect();
        let added: Vec<_> = self
            .added
            .iter()
            .map(|value| faculties::secrets::request::AddedField {
                name: &value.name,
                kind: value.kind,
                value: &value.value,
            })
            .collect();
        let expected_fields: Vec<_> = displayed.fields.iter().map(|field| field.id).collect();
        // The field IDs are checked against the current request in the same
        // faculty observation/write boundary, not just this UI-side read.
        // The local interaction is not proof of a named recipient's identity.
        secrets.request_fulfil(displayed.id, &expected_fields, &requested, &added, None)
    }
}

pub enum EntryAnswer {
    Submit(EntryValue),
    SubmitForm(FormValue),
    Cancelled,
    Unavailable,
}

pub struct SecretPrompt {
    pub request: EntryRequest,
    reply: Option<mpsc::SyncSender<EntryAnswer>>,
    closed: Arc<AtomicBool>,
    deadline: Instant,
}

impl SecretPrompt {
    pub fn is_cancelled(&self) -> bool {
        self.closed.load(Ordering::Acquire) || Instant::now() >= self.deadline
    }

    pub fn cancellation_check(&self) -> impl Fn() -> bool + Send + 'static {
        let closed = self.closed.clone();
        let deadline = self.deadline;
        move || closed.load(Ordering::Acquire) || Instant::now() >= deadline
    }

    pub fn answer(mut self, answer: EntryAnswer) {
        if let Some(reply) = self.reply.take() {
            let answer = if self.is_cancelled() {
                EntryAnswer::Cancelled
            } else {
                answer
            };
            let _ = reply.try_send(answer);
        }
    }
}

impl Drop for SecretPrompt {
    fn drop(&mut self) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.try_send(EntryAnswer::Cancelled);
        }
    }
}

#[derive(Default)]
struct State {
    pending: Option<SecretPrompt>,
    active: Option<mpsc::SyncSender<EntryAnswer>>,
}

#[derive(Clone, Default)]
pub struct SecretEntry {
    state: Arc<Mutex<State>>,
    closed: Arc<AtomicBool>,
}

impl SecretEntry {
    /// Submit presentation metadata to the native UI. Values return only to this
    /// in-process caller; this method is never a model-facing tool.
    pub fn request(&self, request: EntryRequest) -> Result<EntryAnswer> {
        let (reply, receiver) = mpsc::sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(120);
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.closed.load(Ordering::Acquire) {
                return Ok(EntryAnswer::Unavailable);
            }
            if state.active.is_some() {
                bail!("local secret entry is busy; no new prompt or secret was created");
            }
            state.active = Some(reply.clone());
            state.pending = Some(SecretPrompt {
                request,
                reply: Some(reply),
                closed: self.closed.clone(),
                deadline,
            });
        }
        let answer = receiver
            .recv_timeout(Duration::from_secs(120))
            .unwrap_or(EntryAnswer::Cancelled);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active = None;
        state.pending.take();
        // This is the Save admission boundary. Closing before admission wins;
        // a Save admitted before shutdown is ordinary work that may drain.
        if self.closed.load(Ordering::Acquire) || Instant::now() >= deadline {
            Ok(EntryAnswer::Cancelled)
        } else {
            Ok(answer)
        }
    }

    /// Only the platform event-loop thread takes and presents this prompt.
    pub fn take_prompt(&self) -> Option<SecretPrompt> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .take()
    }

    /// Cancel pending AND already-visible entry before draining native calls.
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.closed.store(true, Ordering::Release);
        state.pending.take();
        if let Some(reply) = state.active.take() {
            let _ = reply.try_send(EntryAnswer::Cancelled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        thread,
        time::{Duration, Instant},
    };

    fn request() -> EntryRequest {
        EntryRequest {
            workspace: "synthetic workspace".into(),
            workspace_label: "Test".into(),
            service: "Synthetic service".into(),
            name: "fixture".into(),
            kind: EntryKind::Login,
            protected: false,
            form: None,
        }
    }

    fn visible(bridge: &SecretEntry) -> SecretPrompt {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(prompt) = bridge.take_prompt() {
                return prompt;
            }
            assert!(Instant::now() < deadline, "prompt was not delivered");
            thread::yield_now();
        }
    }

    #[test]
    fn single_prompt_and_dropped_ui_cancel_without_values() {
        let bridge = SecretEntry::default();
        let worker_bridge = bridge.clone();
        let worker = thread::spawn(move || worker_bridge.request(request()).unwrap());
        let prompt = visible(&bridge);
        assert!(bridge.request(request()).is_err());
        drop(prompt);
        assert!(matches!(worker.join().unwrap(), EntryAnswer::Cancelled));
    }

    #[test]
    fn close_cancels_visible_prompt_and_rejects_a_late_save() {
        let bridge = SecretEntry::default();
        let worker_bridge = bridge.clone();
        let worker = thread::spawn(move || worker_bridge.request(request()).unwrap());
        let prompt = visible(&bridge);
        bridge.close();
        assert!(prompt.is_cancelled());
        prompt.answer(EntryAnswer::Submit(EntryValue::secret(Zeroizing::new(
            "invented".into(),
        ))));
        assert!(matches!(worker.join().unwrap(), EntryAnswer::Cancelled));
        assert!(matches!(
            bridge.request(request()).unwrap(),
            EntryAnswer::Unavailable
        ));
    }

    #[test]
    fn close_cancels_queued_prompt() {
        let bridge = SecretEntry::default();
        let worker_bridge = bridge.clone();
        let worker = thread::spawn(move || worker_bridge.request(request()).unwrap());
        let prompt = visible(&bridge);
        // Put it back to exercise the queued state without an AppKit object.
        bridge.state.lock().unwrap().pending = Some(prompt);
        bridge.close();
        assert!(bridge.take_prompt().is_none());
        assert!(matches!(worker.join().unwrap(), EntryAnswer::Cancelled));
    }
}
