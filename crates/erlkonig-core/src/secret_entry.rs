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
pub use triblespace::core::id::Id;
pub use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    #[default]
    Login,
    Secret,
    /// Fulfilling a declared multi-field Secret Request (`faculties::secrets::RequestForm`).
    #[serde(skip_deserializing)]
    Request,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestedEntryField {
    pub id: Id,
    pub name: String,
    pub kind: Option<FieldKind>,
    pub required: bool,
    pub concealed: bool,
}

#[derive(Clone, Debug)]
pub struct EntryRequest {
    pub workspace: String,
    pub workspace_label: String,
    pub service: String,
    pub name: String,
    pub kind: EntryKind,
    pub protected: bool,
    pub reason: Option<String>,
    pub request_id: Option<Id>,
    pub request_fields: Vec<RequestedEntryField>,
}

/// One person-added field entered in the local form. Deliberately neither
/// Debug nor Clone; its value buffer clears on drop.
pub struct AddedEntryField {
    pub name: String,
    pub kind: FieldKind,
    pub value: Zeroizing<String>,
}

/// One value entered for a requested field. Deliberately neither Debug nor
/// Clone; its value buffer clears on drop.
pub struct ProvidedEntryField {
    pub field: Id,
    pub value: Zeroizing<String>,
}

/// Deliberately neither Debug nor Clone. Owned Rust buffers are cleared on
/// drop, without promising total erasure across graphics/IME subsystems.
pub struct EntryValue {
    username: Option<Zeroizing<String>>,
    value: Zeroizing<String>,
    protection: Option<Zeroizing<String>>,
    provided: Vec<ProvidedEntryField>,
    added: Vec<AddedEntryField>,
}

/// Borrow the zeroizing UI buffers only for the admitted write. Login fields
/// stay separate; generic secrets retain their exact UTF-8 bytes unless the
/// person added extra fields (in which case all fields store in one item).
pub(crate) enum EntryInput<'a> {
    Login {
        username: &'a str,
        password: &'a str,
        added: &'a [AddedEntryField],
    },
    Secret {
        value: &'a str,
        added: &'a [AddedEntryField],
    },
    Request {
        provided: &'a [ProvidedEntryField],
        added: &'a [AddedEntryField],
    },
}

fn validate_added_fields(added: &[AddedEntryField]) -> Result<()> {
    for field in added {
        let name = field.name.trim();
        if name.is_empty() || name.chars().count() > 160 || name.chars().any(char::is_control) {
            bail!(
                "Added field name must be 1-160 visible characters. No secret was saved."
            );
        }
        if field.value.is_empty() {
            bail!("Added field requires a nonempty value. No secret was saved.");
        }
    }
    Ok(())
}

impl EntryValue {
    pub fn login(username: Zeroizing<String>, password: Zeroizing<String>) -> Self {
        Self {
            username: Some(username),
            value: password,
            protection: None,
            provided: Vec::new(),
            added: Vec::new(),
        }
    }

    pub fn secret(value: Zeroizing<String>) -> Self {
        Self {
            username: None,
            value,
            protection: None,
            provided: Vec::new(),
            added: Vec::new(),
        }
    }

    pub fn request(
        provided: Vec<ProvidedEntryField>,
        added: Vec<AddedEntryField>,
    ) -> Self {
        Self {
            username: None,
            value: Zeroizing::new(String::new()),
            protection: None,
            provided,
            added,
        }
    }

    pub fn with_added_fields(mut self, added: Vec<AddedEntryField>) -> Self {
        self.added = added;
        self
    }

    pub fn with_protection(mut self, password: Zeroizing<String>) -> Self {
        self.protection = Some(password);
        self
    }

    pub(crate) fn protection(&self) -> Option<faculties::secrets::protected::Protection<'_>> {
        self.protection.as_ref().map(|password| faculties::secrets::protected::Protection {
            password: password.as_bytes(), device: None,
        })
    }

    pub(crate) fn input(&self, kind: EntryKind) -> Result<EntryInput<'_>> {
        validate_added_fields(&self.added)?;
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
                    added: &self.added,
                })
            }
            (EntryKind::Secret, None) => {
                if self.value.is_empty() {
                    bail!(
                        "Local secret entry requires a nonempty value. No secret was saved. Request a new local entry."
                    );
                }
                Ok(EntryInput::Secret {
                    value: &self.value,
                    added: &self.added,
                })
            }
            (EntryKind::Request, None) => Ok(EntryInput::Request {
                provided: &self.provided,
                added: &self.added,
            }),
            _ => bail!("local entry kind mismatch; no secret was saved"),
        }
    }
}

pub enum EntryAnswer {
    Submit(EntryValue),
    Declined,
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
    pub(crate) fn request(&self, request: EntryRequest) -> Result<EntryAnswer> {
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
        let answer = receiver.recv_timeout(Duration::from_secs(120)).unwrap_or(EntryAnswer::Cancelled);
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
            reason: None,
            request_id: None,
            request_fields: Vec::new(),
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
