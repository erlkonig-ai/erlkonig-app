//! Cooperative shared-desktop assistive substrate.
//!
//! Models perception through OS accessibility (`AXUIElement` on macOS,
//! `AT-SPI2` on Linux) and action through virtual keyboard and virtual mouse
//! devices, sharing the same input modalities as the human at the desk rather
//! than introducing a separate AI-only control plane.
//!
//! Safety and dignity invariants:
//! - **Zero focus fighting:** never clicks to steal focus on `type_at_caret`,
//!   and never re-focuses an element after the human intervenes.
//! - **Immediate cooperative yield:** before every keystroke, chord press,
//!   pointer step, and click, checks cancellation, physical human input
//!   (`human_input_epoch`), monotonic OS focus transitions (`focus_generation`,
//!   catching `A -> B -> A` round-trips even with zero pointer motion),
//!   pointer displacement, focused-element identity, and caret position.
//! - **Owned held-input isolation:** `HeldInputGuard` tracks only keys and
//!   mouse buttons pressed by this session and releases them in LIFO order on
//!   yield, error, or drop, never releasing keys held physically by the human.
//! - **Password redaction by construction:** `ElementRole::PasswordField`
//!   always carries `TextValue::Redacted`, and typing into password fields is
//!   refused unless explicitly enabled.
//! - **Public boundary:** transparent assistive pacing only; human-impersonation
//!   timing belongs outside public `erlkonig-app`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Stable backend-scoped identifier for an accessible UI element
/// (e.g. AT-SPI2 `bus_name:object_path` on Linux or `AXUIElement` handle/path on macOS).
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct ElementId(pub String);

impl ElementId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Normalized accessibility role across OS backends.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElementRole {
    Window,
    TextField,
    TextArea,
    PasswordField,
    Button,
    CheckBox,
    ComboBox,
    Link,
    MenuItem,
    Label,
    Container,
    Other(String),
}

/// Text value observed from an accessible element.
///
/// `PasswordField` elements are forced to `TextValue::Redacted` at construction
/// so plaintext secrets cannot be carried through assistive snapshots.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub enum TextValue {
    Absent,
    Plain(String),
    Redacted,
}

/// Screen-space bounding rectangle in logical/screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }

    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        self.is_valid()
            && px >= self.x
            && px <= self.x + self.width
            && py >= self.y
            && py <= self.y + self.height
    }
}

/// Caret and optional selection anchor inside an editable text element.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CaretSelection {
    pub caret: usize,
    pub anchor: Option<usize>,
}

/// One accessible UI element observed from the OS accessibility layer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccessibleElement {
    pub id: ElementId,
    pub role: ElementRole,
    pub name: String,
    pub app_name: Option<String>,
    pub bounds: Option<Rect>,
    pub focused: bool,
    pub editable: bool,
    pub enabled: bool,
    pub caret: Option<CaretSelection>,
    value: TextValue,
}

impl AccessibleElement {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: ElementId,
        role: ElementRole,
        name: impl Into<String>,
        app_name: Option<String>,
        bounds: Option<Rect>,
        focused: bool,
        editable: bool,
        enabled: bool,
        caret: Option<CaretSelection>,
        value: TextValue,
    ) -> Self {
        let safe_value = if role == ElementRole::PasswordField {
            TextValue::Redacted
        } else {
            value
        };
        Self {
            id,
            role,
            name: name.into(),
            app_name,
            bounds,
            focused,
            editable,
            enabled,
            caret,
            value: safe_value,
        }
    }

    pub fn value(&self) -> &TextValue {
        &self.value
    }

    pub fn is_password(&self) -> bool {
        self.role == ElementRole::PasswordField
    }
}

/// Recursive accessibility tree node returned by `accessibility_tree`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccessibleNode {
    pub element: AccessibleElement,
    pub children: Vec<AccessibleNode>,
}

/// Logical virtual keyboard key.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualKey {
    Shift,
    Control,
    Alt,
    Meta,
    Enter,
    Tab,
    Backspace,
    Escape,
    Space,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Char(char),
}

/// Virtual mouse button.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Monotonic human-activity and focus observations from the OS backend.
///
/// - `human_input_epoch` increments strictly on non-virtual (physical human)
///   keyboard, mouse, or scroll events.
/// - `focus_generation` increments on every OS focus transition so even a fast
///   `A -> B -> A` focus bounce with zero pointer motion is detected.
/// - `pointer` is the current cursor coordinate when observable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivitySnapshot {
    pub human_input_epoch: u64,
    pub focus_generation: u64,
    pub pointer: Option<(f64, f64)>,
}

/// Exact reason an assistive action refused or yielded control to the human.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum YieldReason {
    Cancelled,
    HumanInput {
        start_epoch: u64,
        observed_epoch: u64,
    },
    FocusTransitionObserved {
        start_generation: u64,
        observed_generation: u64,
        current_focus: Option<ElementId>,
    },
    PointerUnavailable {
        expected: (f64, f64),
    },
    HumanPointerMoved {
        expected: (f64, f64),
        observed: (f64, f64),
        delta_px: f64,
    },
    FocusChanged {
        expected: ElementId,
        observed: Option<ElementId>,
    },
    CaretMoved {
        expected: CaretSelection,
        observed: Option<CaretSelection>,
    },
    UnsettledEdit {
        expected_caret: CaretSelection,
        observed_caret: Option<CaretSelection>,
    },
    ElementDisappearedOrReplaced {
        expected: ElementId,
        observed: Option<ElementId>,
    },
    RoleMismatch {
        expected: ElementRole,
        observed: ElementRole,
    },
    NotEditable {
        element: ElementId,
        role: ElementRole,
    },
    PasswordFieldRefused {
        element: ElementId,
    },
    NoFocusedElement,
    TargetNotFound {
        expected: ElementId,
    },
    TargetHasNoBounds {
        expected: ElementId,
    },
}

/// Outcome of `AssistiveDesk::type_at_caret`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TypeOutcome {
    Completed {
        typed: String,
        element: ElementId,
        final_caret: Option<CaretSelection>,
        /// `true` when the last emitted character's caret/value advance was
        /// observed settled in accessibility; `false` when the final character
        /// was posted asynchronously and had not yet appeared on immediate read.
        observed_settled: bool,
    },
    Yielded {
        reason: YieldReason,
        typed: String,
        remaining: String,
        current_focus: Option<AccessibleElement>,
        released_keys: Vec<VirtualKey>,
    },
    Refused {
        reason: YieldReason,
        current_focus: Option<AccessibleElement>,
    },
}

/// Outcome of `AssistiveDesk::click_element`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ClickOutcome {
    Completed {
        element: ElementId,
        position: (f64, f64),
        button: MouseButton,
    },
    Yielded {
        reason: YieldReason,
        clicks_emitted: usize,
        current_focus: Option<AccessibleElement>,
        released_buttons: Vec<MouseButton>,
        released_keys: Vec<VirtualKey>,
    },
    Refused {
        reason: YieldReason,
    },
}

/// Outcome of `AssistiveDesk::press_chord`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChordOutcome {
    Completed {
        modifiers: Vec<VirtualKey>,
        key: VirtualKey,
    },
    Yielded {
        reason: YieldReason,
        key_emitted: bool,
        current_focus: Option<AccessibleElement>,
        released_keys: Vec<VirtualKey>,
    },
    Refused {
        reason: YieldReason,
    },
}

/// Configuration for cooperative assistive desktop actions.
///
/// Uses transparent, uniform assistive pacing; human-impersonation timing
/// plugins belong outside public `erlkonig-app`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeskConfig {
    pub inter_key_delay: Duration,
    pub pointer_step_delay: Duration,
    pub pointer_steps: usize,
    pub pointer_yield_deadzone_px: f64,
    pub allow_password_typing: bool,
    pub chord_ascii_uppercase: bool,
}

impl Default for DeskConfig {
    fn default() -> Self {
        Self {
            inter_key_delay: Duration::from_millis(12),
            pointer_step_delay: Duration::from_millis(8),
            pointer_steps: 6,
            pointer_yield_deadzone_px: 6.0,
            allow_password_typing: false,
            chord_ascii_uppercase: false,
        }
    }
}

/// Minimal platform seam for OS accessibility perception and virtual input.
pub trait AssistiveBackend {
    /// Currently focused accessible element, if any.
    fn focused_element(&mut self) -> Result<Option<AccessibleElement>>;

    /// Accessible element at screen coordinates `(x, y)`, if any.
    fn element_at(&mut self, x: f64, y: f64) -> Result<Option<AccessibleElement>>;

    /// Look up an element by its `ElementId` in the current accessibility tree.
    fn element_by_id(&mut self, id: &ElementId) -> Result<Option<AccessibleElement>> {
        let tree = self.accessibility_tree(16)?;
        Ok(find_node_by_id(&tree, id).cloned())
    }

    /// Snapshot of top-level windows and their accessible children up to `max_depth`.
    fn accessibility_tree(&mut self, max_depth: usize) -> Result<Vec<AccessibleNode>>;

    /// Current monotonic human-activity epoch, focus generation, and cursor coordinate.
    fn activity_snapshot(&mut self) -> Result<ActivitySnapshot>;

    /// Emit a virtual key-down event (tagged as virtual so it never bumps `human_input_epoch`).
    fn key_down(&mut self, key: VirtualKey) -> Result<()>;

    /// Emit a virtual key-up event.
    fn key_up(&mut self, key: VirtualKey) -> Result<()>;

    /// Emit one Unicode character through the virtual keyboard.
    fn type_char(&mut self, ch: char) -> Result<()>;

    /// Move the virtual pointer to `(x, y)` (tagged as virtual).
    fn mouse_move(&mut self, x: f64, y: f64) -> Result<()>;

    /// Press a virtual mouse button at the current pointer position.
    fn mouse_down(&mut self, button: MouseButton) -> Result<()>;

    /// Release a virtual mouse button at the current pointer position.
    fn mouse_up(&mut self, button: MouseButton) -> Result<()>;

    /// Pause between assistive steps (virtualizable in deterministic tests).
    fn sleep(&mut self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }
}

/// Depth-first search returning the matching `AccessibleNode` subtree.
pub fn find_node_tree_by_id<'a>(
    nodes: &'a [AccessibleNode],
    id: &ElementId,
) -> Option<&'a AccessibleNode> {
    for node in nodes {
        if &node.element.id == id {
            return Some(node);
        }
        if let Some(found) = find_node_tree_by_id(&node.children, id) {
            return Some(found);
        }
    }
    None
}

/// Depth-first search for an element ID inside an accessibility forest.
pub fn find_node_by_id<'a>(
    nodes: &'a [AccessibleNode],
    id: &ElementId,
) -> Option<&'a AccessibleElement> {
    find_node_tree_by_id(nodes, id).map(|n| &n.element)
}

/// RAII guard tracking strictly the virtual keys and mouse buttons pressed by
/// the current assistive action.
///
/// Guarantees LIFO release of owned inputs on yield, error, or panic without
/// ever emitting key-up or button-up for keys held physically by the human.
pub struct HeldInputGuard<'a, B: AssistiveBackend + ?Sized> {
    backend: &'a mut B,
    held_keys: Vec<VirtualKey>,
    held_buttons: Vec<MouseButton>,
}

impl<'a, B: AssistiveBackend + ?Sized> HeldInputGuard<'a, B> {
    pub fn new(backend: &'a mut B) -> Self {
        Self {
            backend,
            held_keys: Vec::new(),
            held_buttons: Vec::new(),
        }
    }

    pub fn backend(&mut self) -> &mut B {
        self.backend
    }

    pub fn press_key(&mut self, key: VirtualKey) -> Result<()> {
        self.backend.key_down(key)?;
        if !self.held_keys.contains(&key) {
            self.held_keys.push(key);
        }
        Ok(())
    }

    pub fn release_key(&mut self, key: VirtualKey) -> Result<()> {
        if let Some(pos) = self.held_keys.iter().rposition(|k| *k == key) {
            self.held_keys.remove(pos);
            self.backend.key_up(key)?;
        }
        Ok(())
    }

    pub fn press_button(&mut self, button: MouseButton) -> Result<()> {
        self.backend.mouse_down(button)?;
        if !self.held_buttons.contains(&button) {
            self.held_buttons.push(button);
        }
        Ok(())
    }

    pub fn release_button(&mut self, button: MouseButton) -> Result<()> {
        if let Some(pos) = self.held_buttons.iter().rposition(|b| *b == button) {
            self.held_buttons.remove(pos);
            self.backend.mouse_up(button)?;
        }
        Ok(())
    }

    /// Explicitly release every key and mouse button currently held by this guard
    /// in reverse press order, returning exactly what was released.
    pub fn release_all_owned(&mut self) -> (Vec<VirtualKey>, Vec<MouseButton>) {
        let mut released_buttons = Vec::with_capacity(self.held_buttons.len());
        while let Some(button) = self.held_buttons.pop() {
            let _ = self.backend.mouse_up(button);
            released_buttons.push(button);
        }
        let mut released_keys = Vec::with_capacity(self.held_keys.len());
        while let Some(key) = self.held_keys.pop() {
            let _ = self.backend.key_up(key);
            released_keys.push(key);
        }
        (released_keys, released_buttons)
    }
}

impl<B: AssistiveBackend + ?Sized> Drop for HeldInputGuard<'_, B> {
    fn drop(&mut self) {
        let _ = self.release_all_owned();
    }
}

/// Cooperative shared-desktop driver built over an `AssistiveBackend`.
pub struct AssistiveDesk<B: AssistiveBackend> {
    backend: B,
    config: DeskConfig,
}

impl<B: AssistiveBackend> AssistiveDesk<B> {
    pub fn new(backend: B, config: DeskConfig) -> Self {
        Self { backend, config }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn config(&self) -> DeskConfig {
        self.config
    }

    /// Observe the currently focused accessible element without mutating state.
    pub fn inspect_focus(&mut self) -> Result<Option<AccessibleElement>> {
        self.backend.focused_element()
    }

    /// Type `text` directly at the human's current caret without clicking or
    /// stealing focus.
    ///
    /// Yields immediately if the human moves focus (including an `A -> B -> A`
    /// bounce with zero pointer motion), moves the caret inside the same field,
    /// presses a physical key/button, nudges the mouse beyond the deadzone, or
    /// cancels the action. Releases only own held keys and leaves focus untouched.
    pub fn type_at_caret(
        &mut self,
        text: &str,
        expected_focus: Option<&ElementId>,
        cancel: &AtomicBool,
    ) -> Result<TypeOutcome> {
        if cancel.load(Ordering::Acquire) {
            return Ok(TypeOutcome::Refused {
                reason: YieldReason::Cancelled,
                current_focus: self.backend.focused_element().ok().flatten(),
            });
        }

        let Some(initial_focus) = self.backend.focused_element()? else {
            return Ok(TypeOutcome::Refused {
                reason: YieldReason::NoFocusedElement,
                current_focus: None,
            });
        };

        if let Some(expected) = expected_focus {
            if &initial_focus.id != expected {
                return Ok(TypeOutcome::Refused {
                    reason: YieldReason::FocusChanged {
                        expected: expected.clone(),
                        observed: Some(initial_focus.id.clone()),
                    },
                    current_focus: Some(initial_focus),
                });
            }
        }

        if initial_focus.is_password() && !self.config.allow_password_typing {
            return Ok(TypeOutcome::Refused {
                reason: YieldReason::PasswordFieldRefused {
                    element: initial_focus.id.clone(),
                },
                current_focus: Some(initial_focus),
            });
        }

        if !initial_focus.editable {
            return Ok(TypeOutcome::Refused {
                reason: YieldReason::NotEditable {
                    element: initial_focus.id.clone(),
                    role: initial_focus.role.clone(),
                },
                current_focus: Some(initial_focus),
            });
        }

        let pinned_id = initial_focus.id.clone();
        let baseline = self.backend.activity_snapshot()?;
        let mut caret_expect = initial_focus
            .caret
            .map(|c| CaretExpectation::from_initial(c, initial_focus.value()));
        let mut typed = String::new();
        let mut chars = text.char_indices().peekable();
        let mut guard = HeldInputGuard::new(&mut self.backend);

        while let Some((byte_idx, ch)) = chars.next() {
            if let Some(reason) = check_typing_yield(
                guard.backend(),
                &pinned_id,
                baseline,
                &mut caret_expect,
                self.config.pointer_yield_deadzone_px,
                cancel,
            )? {
                let (released_keys, _) = guard.release_all_owned();
                let current_focus = guard.backend().focused_element().ok().flatten();
                return Ok(TypeOutcome::Yielded {
                    reason,
                    typed,
                    remaining: text[byte_idx..].to_owned(),
                    current_focus,
                    released_keys,
                });
            }

            if self.config.chord_ascii_uppercase && ch.is_ascii_uppercase() {
                guard.press_key(VirtualKey::Shift)?;
                if let Some(reason) = check_typing_yield(
                    guard.backend(),
                    &pinned_id,
                    baseline,
                    &mut caret_expect,
                    self.config.pointer_yield_deadzone_px,
                    cancel,
                )? {
                    let (released_keys, _) = guard.release_all_owned();
                    let current_focus = guard.backend().focused_element().ok().flatten();
                    return Ok(TypeOutcome::Yielded {
                        reason,
                        typed,
                        remaining: text[byte_idx..].to_owned(),
                        current_focus,
                        released_keys,
                    });
                }
                let lower = VirtualKey::Char(ch.to_ascii_lowercase());
                guard.press_key(lower)?;
                guard.release_key(lower)?;
                guard.release_key(VirtualKey::Shift)?;
            } else {
                guard.backend().type_char(ch)?;
            }

            typed.push(ch);
            if let Some(exp) = caret_expect.as_mut() {
                exp.record_emitted(ch);
            }

            // Observe immediate caret/value if the backend applied the edit synchronously;
            // if still in flight asynchronously, `CaretExpectation` remains pending
            // until checked before the next character (after `sleep`).
            if let Some(after) = guard.backend().focused_element()? {
                if after.id == pinned_id {
                    if let (Some(exp), Some(obs)) = (caret_expect.as_mut(), after.caret) {
                        exp.observe_after_emit(obs, after.value());
                    }
                }
            }

            if chars.peek().is_some() {
                guard.backend().sleep(self.config.inter_key_delay);
            }
        }

        drop(guard);
        let final_el = self
            .backend
            .focused_element()
            .ok()
            .flatten()
            .filter(|e| e.id == pinned_id);
        let observed_settled = match (&mut caret_expect, final_el.as_ref()) {
            (Some(exp), Some(el)) => {
                if let Some(obs) = el.caret {
                    exp.observe_after_emit(obs, el.value());
                }
                exp.is_settled()
            }
            (Some(exp), None) => exp.is_settled(),
            (None, _) => true,
        };
        let final_caret = final_el
            .and_then(|e| e.caret)
            .or_else(|| caret_expect.map(CaretExpectation::expected_selection));
        Ok(TypeOutcome::Completed {
            typed,
            element: pinned_id,
            final_caret,
            observed_settled,
        })
    }

    /// Press a modifier chord (e.g. `[Control], Char('c')`) with yield checks
    /// before and between pressing modifiers and the main key.
    pub fn press_chord(
        &mut self,
        modifiers: &[VirtualKey],
        key: VirtualKey,
        expected_focus: Option<&ElementId>,
        cancel: &AtomicBool,
    ) -> Result<ChordOutcome> {
        if cancel.load(Ordering::Acquire) {
            return Ok(ChordOutcome::Refused {
                reason: YieldReason::Cancelled,
            });
        }
        let baseline = self.backend.activity_snapshot()?;
        if let Some(expected) = expected_focus {
            let observed = self.backend.focused_element()?.map(|e| e.id);
            if observed.as_ref() != Some(expected) {
                return Ok(ChordOutcome::Refused {
                    reason: YieldReason::FocusChanged {
                        expected: expected.clone(),
                        observed,
                    },
                });
            }
        }

        let mut guard = HeldInputGuard::new(&mut self.backend);
        for &m in modifiers {
            if let Some(reason) = check_activity_and_focus_yield(
                guard.backend(),
                expected_focus,
                baseline,
                self.config.pointer_yield_deadzone_px,
                cancel,
            )? {
                let (released_keys, _) = guard.release_all_owned();
                let current_focus = guard.backend().focused_element().ok().flatten();
                return Ok(ChordOutcome::Yielded {
                    reason,
                    key_emitted: false,
                    current_focus,
                    released_keys,
                });
            }
            guard.press_key(m)?;
        }

        if let Some(reason) = check_activity_and_focus_yield(
            guard.backend(),
            expected_focus,
            baseline,
            self.config.pointer_yield_deadzone_px,
            cancel,
        )? {
            let (released_keys, _) = guard.release_all_owned();
            let current_focus = guard.backend().focused_element().ok().flatten();
            return Ok(ChordOutcome::Yielded {
                reason,
                key_emitted: false,
                current_focus,
                released_keys,
            });
        }

        guard.press_key(key)?;
        guard.release_key(key)?;
        let _ = guard.release_all_owned();
        Ok(ChordOutcome::Completed {
            modifiers: modifiers.to_vec(),
            key,
        })
    }

    /// Glide the virtual pointer to `target_id` and click `button`, guarding
    /// every step against human takeover and re-verifying element identity at
    /// arrival before emitting `mouse_down`.
    pub fn click_element(
        &mut self,
        target_id: &ElementId,
        expected_role: Option<&ElementRole>,
        button: MouseButton,
        cancel: &AtomicBool,
    ) -> Result<ClickOutcome> {
        if cancel.load(Ordering::Acquire) {
            return Ok(ClickOutcome::Refused {
                reason: YieldReason::Cancelled,
            });
        }

        let Some(target) = self.backend.element_by_id(target_id)? else {
            return Ok(ClickOutcome::Refused {
                reason: YieldReason::TargetNotFound {
                    expected: target_id.clone(),
                },
            });
        };

        if let Some(role) = expected_role {
            if &target.role != role {
                return Ok(ClickOutcome::Refused {
                    reason: YieldReason::RoleMismatch {
                        expected: role.clone(),
                        observed: target.role,
                    },
                });
            }
        }

        let Some(bounds) = target.bounds.filter(|b| b.is_valid()) else {
            return Ok(ClickOutcome::Refused {
                reason: YieldReason::TargetHasNoBounds {
                    expected: target_id.clone(),
                },
            });
        };

        let (tx, ty) = bounds.center();
        let baseline = self.backend.activity_snapshot()?;
        let (sx, sy) = baseline.pointer.unwrap_or((tx, ty));
        let steps = self.config.pointer_steps.max(1);
        let mut expected_pointer = baseline.pointer;
        let mut prev_pointer = baseline.pointer;
        let mut guard = HeldInputGuard::new(&mut self.backend);

        for step in 1..=steps {
            if let Some(reason) = check_pointer_activity_yield(
                guard.backend(),
                baseline.human_input_epoch,
                expected_pointer,
                prev_pointer,
                false,
                self.config.pointer_yield_deadzone_px,
                cancel,
            )? {
                let (released_keys, released_buttons) = guard.release_all_owned();
                let current_focus = guard.backend().focused_element().ok().flatten();
                return Ok(ClickOutcome::Yielded {
                    reason,
                    clicks_emitted: 0,
                    current_focus,
                    released_buttons,
                    released_keys,
                });
            }
            let frac = step as f64 / steps as f64;
            let nx = sx + (tx - sx) * frac;
            let ny = sy + (ty - sy) * frac;
            prev_pointer = expected_pointer;
            guard.backend().mouse_move(nx, ny)?;
            expected_pointer = Some((nx, ny));
            guard.backend().sleep(self.config.pointer_step_delay);
        }

        // Pre-click arrival check: require the observed pointer to have actually
        // arrived at `(tx, ty)` (`prev_pointer = None`, never accepting a stale
        // `prev_pointer` over another control) and confirm the target (or one
        // of its inner label/icon descendants) still sits under `(tx, ty)`.
        if let Some(reason) = check_pointer_activity_yield(
            guard.backend(),
            baseline.human_input_epoch,
            expected_pointer,
            None,
            true,
            self.config.pointer_yield_deadzone_px,
            cancel,
        )? {
            let (released_keys, released_buttons) = guard.release_all_owned();
            let current_focus = guard.backend().focused_element().ok().flatten();
            return Ok(ClickOutcome::Yielded {
                reason,
                clicks_emitted: 0,
                current_focus,
                released_buttons,
                released_keys,
            });
        }

        let arrival = guard.backend().element_at(tx, ty)?;
        match arrival {
            Some(hit) if &hit.id == target_id => {
                if let Some(role) = expected_role {
                    if &hit.role != role {
                        let (released_keys, released_buttons) = guard.release_all_owned();
                        let current_focus = guard.backend().focused_element().ok().flatten();
                        return Ok(ClickOutcome::Yielded {
                            reason: YieldReason::RoleMismatch {
                                expected: role.clone(),
                                observed: hit.role,
                            },
                            clicks_emitted: 0,
                            current_focus,
                            released_buttons,
                            released_keys,
                        });
                    }
                }
            }
            Some(hit) => {
                // Allow inner label/icon child hits that belong strictly inside `target_id`
                // while still rejecting any sibling or overlapping modal element.
                let tree = guard.backend().accessibility_tree(16)?;
                let is_descendant = find_node_tree_by_id(&tree, target_id)
                    .is_some_and(|sub| find_node_by_id(&sub.children, &hit.id).is_some());
                if !is_descendant {
                    let (released_keys, released_buttons) = guard.release_all_owned();
                    let current_focus = guard.backend().focused_element().ok().flatten();
                    return Ok(ClickOutcome::Yielded {
                        reason: YieldReason::ElementDisappearedOrReplaced {
                            expected: target_id.clone(),
                            observed: Some(hit.id),
                        },
                        clicks_emitted: 0,
                        current_focus,
                        released_buttons,
                        released_keys,
                    });
                }
            }
            None => {
                let (released_keys, released_buttons) = guard.release_all_owned();
                let current_focus = guard.backend().focused_element().ok().flatten();
                return Ok(ClickOutcome::Yielded {
                    reason: YieldReason::ElementDisappearedOrReplaced {
                        expected: target_id.clone(),
                        observed: None,
                    },
                    clicks_emitted: 0,
                    current_focus,
                    released_buttons,
                    released_keys,
                });
            }
        }

        // Final human-activity and pointer-position check AFTER `element_at`
        // and immediately before `mouse_down`, requiring observed pointer at
        // `(tx, ty)` (`prev_pointer = None`).
        if let Some(reason) = check_pointer_activity_yield(
            guard.backend(),
            baseline.human_input_epoch,
            expected_pointer,
            None,
            true,
            self.config.pointer_yield_deadzone_px,
            cancel,
        )? {
            let (released_keys, released_buttons) = guard.release_all_owned();
            let current_focus = guard.backend().focused_element().ok().flatten();
            return Ok(ClickOutcome::Yielded {
                reason,
                clicks_emitted: 0,
                current_focus,
                released_buttons,
                released_keys,
            });
        }

        guard.press_button(button)?;
        guard.release_button(button)?;
        Ok(ClickOutcome::Completed {
            element: target_id.clone(),
            position: (tx, ty),
            button,
        })
    }
}

fn pointer_delta(a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    (dx * dx + dy * dy).sqrt()
}

fn check_pointer_activity_yield<B: AssistiveBackend + ?Sized>(
    backend: &mut B,
    start_epoch: u64,
    expected_pointer: Option<(f64, f64)>,
    prev_pointer: Option<(f64, f64)>,
    require_pointer_observation: bool,
    deadzone_px: f64,
    cancel: &AtomicBool,
) -> Result<Option<YieldReason>> {
    if cancel.load(Ordering::Acquire) {
        return Ok(Some(YieldReason::Cancelled));
    }
    let snap = backend.activity_snapshot()?;
    if snap.human_input_epoch != start_epoch {
        return Ok(Some(YieldReason::HumanInput {
            start_epoch,
            observed_epoch: snap.human_input_epoch,
        }));
    }
    if require_pointer_observation && snap.pointer.is_none() {
        if let Some(expected) = expected_pointer {
            return Ok(Some(YieldReason::PointerUnavailable { expected }));
        }
    }
    if let (Some(exp), Some(obs)) = (expected_pointer, snap.pointer) {
        let delta_exp = pointer_delta(exp, obs);
        // Allow an asynchronous pointer move still sitting at the previous
        // virtual step (`prev_pointer`), while catching any lateral or
        // unexpected human displacement beyond `deadzone_px`.
        let within_prev = prev_pointer.is_some_and(|p| pointer_delta(p, obs) <= deadzone_px);
        if delta_exp > deadzone_px && !within_prev {
            return Ok(Some(YieldReason::HumanPointerMoved {
                expected: exp,
                observed: obs,
                delta_px: delta_exp,
            }));
        }
    }
    Ok(None)
}

fn check_activity_and_focus_yield<B: AssistiveBackend + ?Sized>(
    backend: &mut B,
    expected_focus: Option<&ElementId>,
    baseline: ActivitySnapshot,
    deadzone_px: f64,
    cancel: &AtomicBool,
) -> Result<Option<YieldReason>> {
    if cancel.load(Ordering::Acquire) {
        return Ok(Some(YieldReason::Cancelled));
    }
    let snap = backend.activity_snapshot()?;
    if snap.human_input_epoch != baseline.human_input_epoch {
        return Ok(Some(YieldReason::HumanInput {
            start_epoch: baseline.human_input_epoch,
            observed_epoch: snap.human_input_epoch,
        }));
    }
    if let (Some(exp), Some(obs)) = (baseline.pointer, snap.pointer) {
        let delta = pointer_delta(exp, obs);
        if delta > deadzone_px {
            return Ok(Some(YieldReason::HumanPointerMoved {
                expected: exp,
                observed: obs,
                delta_px: delta,
            }));
        }
    }
    if snap.focus_generation != baseline.focus_generation {
        let current_focus = backend.focused_element()?.map(|e| e.id);
        return Ok(Some(YieldReason::FocusTransitionObserved {
            start_generation: baseline.focus_generation,
            observed_generation: snap.focus_generation,
            current_focus,
        }));
    }
    if let Some(expected) = expected_focus {
        let current = backend.focused_element()?;
        if current.as_ref().map(|e| &e.id) != Some(expected) {
            return Ok(Some(YieldReason::FocusChanged {
                expected: expected.clone(),
                observed: current.map(|e| e.id),
            }));
        }
    }
    Ok(None)
}

/// Tracks expected caret and plain-text length across synchronous and
/// asynchronously delivered virtual keystrokes.
///
/// Before sending the next character, any previously posted edit must have
/// settled cleanly:
/// - If the caret advanced to the expected post-edit offset, it settles.
/// - If the plain text value changed while the caret stayed at the old offset
///   (e.g. own character landed and human moved caret back), returns `CaretMoved`.
/// - If the edit is still completely unsettled before the next character,
///   returns `UnsettledEdit` rather than blindly typing into an ambiguous state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CaretExpectation {
    initial: CaretSelection,
    base: usize,
    base_value_chars: Option<usize>,
    pending_chars: usize,
    pending_utf16: usize,
    selection_collapse_base: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CaretCheck {
    Settled,
    Unsettled,
    Moved,
}

impl CaretExpectation {
    fn from_initial(initial: CaretSelection, value: &TextValue) -> Self {
        let selection_collapse_base = initial.anchor.map(|a| a.min(initial.caret));
        let base_value_chars = match value {
            TextValue::Plain(s) => Some(s.chars().count()),
            _ => None,
        };
        Self {
            initial,
            base: initial.caret,
            base_value_chars,
            pending_chars: 0,
            pending_utf16: 0,
            selection_collapse_base,
        }
    }

    fn record_emitted(&mut self, ch: char) {
        self.pending_chars += 1;
        self.pending_utf16 += ch.len_utf16();
    }

    fn is_settled(&self) -> bool {
        self.pending_chars == 0
    }

    fn expected_selection(self) -> CaretSelection {
        if self.pending_chars == 0 {
            if self.selection_collapse_base.is_some() {
                self.initial
            } else {
                CaretSelection {
                    caret: self.base,
                    anchor: None,
                }
            }
        } else {
            let origin = self.selection_collapse_base.unwrap_or(self.base);
            CaretSelection {
                caret: origin + self.pending_chars,
                anchor: None,
            }
        }
    }

    fn check_and_settle(&mut self, observed: CaretSelection, value: &TextValue) -> CaretCheck {
        let obs_value_chars = match value {
            TextValue::Plain(s) => Some(s.chars().count()),
            _ => None,
        };

        if self.pending_chars == 0 {
            if self.selection_collapse_base.is_some() {
                return if observed == self.initial {
                    CaretCheck::Settled
                } else {
                    CaretCheck::Moved
                };
            }
            return if observed.anchor.is_none() && observed.caret == self.base {
                CaretCheck::Settled
            } else {
                CaretCheck::Moved
            };
        }

        // Selection active before first character:
        if let Some(sel_start) = self.selection_collapse_base {
            if observed.anchor.is_none()
                && (observed.caret == sel_start + self.pending_chars
                    || observed.caret == sel_start + self.pending_utf16)
            {
                self.selection_collapse_base = None;
                self.base = observed.caret;
                self.base_value_chars = obs_value_chars;
                self.pending_chars = 0;
                self.pending_utf16 = 0;
                return CaretCheck::Settled;
            }
            if observed == self.initial && obs_value_chars == self.base_value_chars {
                return CaretCheck::Unsettled;
            }
            return CaretCheck::Moved;
        }

        if observed.anchor.is_some() {
            return CaretCheck::Moved;
        }

        // Exact settlement of pending own keystrokes (Unicode scalars or UTF-16 units):
        if observed.caret == self.base + self.pending_chars
            || observed.caret == self.base + self.pending_utf16
        {
            self.base = observed.caret;
            self.base_value_chars = obs_value_chars;
            self.pending_chars = 0;
            self.pending_utf16 = 0;
            return CaretCheck::Settled;
        }

        // Still at the pre-edit offset: distinguish genuinely delayed delivery
        // (text value unchanged) from an edit that already landed followed by
        // the human moving the caret back to the old offset (text value changed).
        if observed.caret == self.base {
            if let (Some(base_len), Some(obs_len)) = (self.base_value_chars, obs_value_chars) {
                if obs_len != base_len {
                    return CaretCheck::Moved;
                }
            }
            return CaretCheck::Unsettled;
        }

        CaretCheck::Moved
    }

    fn observe_after_emit(&mut self, observed: CaretSelection, value: &TextValue) {
        let _ = self.check_and_settle(observed, value);
    }
}

fn check_typing_yield<B: AssistiveBackend + ?Sized>(
    backend: &mut B,
    pinned_id: &ElementId,
    baseline: ActivitySnapshot,
    caret_expect: &mut Option<CaretExpectation>,
    deadzone_px: f64,
    cancel: &AtomicBool,
) -> Result<Option<YieldReason>> {
    // Single `activity_snapshot()` + single `focused_element()` read per character.
    if cancel.load(Ordering::Acquire) {
        return Ok(Some(YieldReason::Cancelled));
    }
    let snap = backend.activity_snapshot()?;
    if snap.human_input_epoch != baseline.human_input_epoch {
        return Ok(Some(YieldReason::HumanInput {
            start_epoch: baseline.human_input_epoch,
            observed_epoch: snap.human_input_epoch,
        }));
    }
    if let (Some(exp), Some(obs)) = (baseline.pointer, snap.pointer) {
        let delta = pointer_delta(exp, obs);
        if delta > deadzone_px {
            return Ok(Some(YieldReason::HumanPointerMoved {
                expected: exp,
                observed: obs,
                delta_px: delta,
            }));
        }
    }
    let current = backend.focused_element()?;
    if snap.focus_generation != baseline.focus_generation {
        return Ok(Some(YieldReason::FocusTransitionObserved {
            start_generation: baseline.focus_generation,
            observed_generation: snap.focus_generation,
            current_focus: current.map(|e| e.id),
        }));
    }
    let Some(el) = current else {
        return Ok(Some(YieldReason::FocusChanged {
            expected: pinned_id.clone(),
            observed: None,
        }));
    };
    if &el.id != pinned_id {
        return Ok(Some(YieldReason::FocusChanged {
            expected: pinned_id.clone(),
            observed: Some(el.id),
        }));
    }
    if let Some(exp) = caret_expect.as_mut() {
        match el.caret {
            Some(obs) => match exp.check_and_settle(obs, el.value()) {
                CaretCheck::Settled => {}
                CaretCheck::Unsettled => {
                    return Ok(Some(YieldReason::UnsettledEdit {
                        expected_caret: exp.expected_selection(),
                        observed_caret: Some(obs),
                    }));
                }
                CaretCheck::Moved => {
                    return Ok(Some(YieldReason::CaretMoved {
                        expected: exp.expected_selection(),
                        observed: Some(obs),
                    }));
                }
            },
            None => {
                return Ok(Some(YieldReason::CaretMoved {
                    expected: exp.expected_selection(),
                    observed: None,
                }));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Clone, Debug)]
    struct MockField {
        id: ElementId,
        role: ElementRole,
        name: String,
        bounds: Rect,
        editable: bool,
        text: String,
        caret: usize,
        anchor: Option<usize>,
    }

    impl MockField {
        fn to_accessible(&self, focused: bool) -> AccessibleElement {
            AccessibleElement::new(
                self.id.clone(),
                self.role.clone(),
                self.name.clone(),
                Some("TestForm".into()),
                Some(self.bounds),
                focused,
                self.editable,
                true,
                Some(CaretSelection {
                    caret: self.caret,
                    anchor: self.anchor,
                }),
                TextValue::Plain(self.text.clone()),
            )
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    enum EmittedEvent {
        KeyDown(VirtualKey),
        KeyUp(VirtualKey),
        Char(char),
        MouseMove(f64, f64),
        MouseDown(MouseButton),
        MouseUp(MouseButton),
    }

    type Hook = Box<dyn FnMut(&mut MockDesktop)>;

    struct MockDesktop {
        fields: BTreeMap<String, MockField>,
        z_order: Vec<String>,
        focused: Option<String>,
        human_input_epoch: u64,
        focus_generation: u64,
        pointer: (f64, f64),
        human_held_keys: Vec<VirtualKey>,
        events: Vec<EmittedEvent>,
        async_char_delivery: bool,
        pending_async_chars: Vec<char>,
        sleep_count: usize,
        on_sleep: BTreeMap<usize, Hook>,
        on_key_down: BTreeMap<usize, Hook>,
        key_down_count: usize,
        on_mouse_move: BTreeMap<usize, Hook>,
        mouse_move_count: usize,
        on_element_at: Option<Hook>,
        drop_async_chars: bool,
        stale_pointer_on_move: bool,
        pointer_unavailable: bool,
    }

    impl MockDesktop {
        fn two_field_form() -> Self {
            let mut fields = BTreeMap::new();
            fields.insert(
                "field_a".into(),
                MockField {
                    id: ElementId("field_a".into()),
                    role: ElementRole::TextField,
                    name: "Field A".into(),
                    bounds: Rect { x: 20.0, y: 20.0, width: 300.0, height: 32.0 },
                    editable: true,
                    text: "hello ".into(),
                    caret: 6,
                    anchor: None,
                },
            );
            fields.insert(
                "field_b".into(),
                MockField {
                    id: ElementId("field_b".into()),
                    role: ElementRole::TextField,
                    name: "Field B".into(),
                    bounds: Rect { x: 20.0, y: 70.0, width: 300.0, height: 32.0 },
                    editable: true,
                    text: String::new(),
                    caret: 0,
                    anchor: None,
                },
            );
            fields.insert(
                "secret_pw".into(),
                MockField {
                    id: ElementId("secret_pw".into()),
                    role: ElementRole::PasswordField,
                    name: "Secret Password".into(),
                    bounds: Rect { x: 20.0, y: 120.0, width: 300.0, height: 32.0 },
                    editable: true,
                    text: "hunter2".into(),
                    caret: 7,
                    anchor: None,
                },
            );
            fields.insert(
                "save_btn".into(),
                MockField {
                    id: ElementId("save_btn".into()),
                    role: ElementRole::Button,
                    name: "Save".into(),
                    bounds: Rect { x: 20.0, y: 180.0, width: 120.0, height: 36.0 },
                    editable: false,
                    text: "Save".into(),
                    caret: 0,
                    anchor: None,
                },
            );
            Self {
                fields,
                z_order: vec![
                    "field_a".into(),
                    "field_b".into(),
                    "secret_pw".into(),
                    "save_btn".into(),
                ],
                focused: Some("field_a".into()),
                human_input_epoch: 0,
                focus_generation: 1,
                pointer: (100.0, 36.0),
                human_held_keys: Vec::new(),
                events: Vec::new(),
                async_char_delivery: false,
                pending_async_chars: Vec::new(),
                sleep_count: 0,
                on_sleep: BTreeMap::new(),
                on_key_down: BTreeMap::new(),
                key_down_count: 0,
                on_mouse_move: BTreeMap::new(),
                mouse_move_count: 0,
                on_element_at: None,
                drop_async_chars: false,
                stale_pointer_on_move: false,
                pointer_unavailable: false,
            }
        }

        fn set_focus(&mut self, target: Option<&str>) {
            let next = target.map(str::to_owned);
            if self.focused != next {
                self.focused = next;
                self.focus_generation += 1;
            }
        }

        fn human_click_field(&mut self, target: &str) {
            self.human_input_epoch += 1;
            if let Some(f) = self.fields.get(target) {
                self.pointer = f.bounds.center();
            }
            self.set_focus(Some(target));
        }

        fn insert_char_into_focused(&mut self, ch: char) {
            let Some(id) = self.focused.clone() else {
                return;
            };
            if let Some(f) = self.fields.get_mut(&id) {
                if !f.editable {
                    return;
                }
                if let Some(anchor) = f.anchor.take() {
                    let lo = anchor.min(f.caret);
                    let hi = anchor.max(f.caret);
                    let lo_byte = f.text.char_indices().nth(lo).map(|(i, _)| i).unwrap_or(f.text.len());
                    let hi_byte = f.text.char_indices().nth(hi).map(|(i, _)| i).unwrap_or(f.text.len());
                    let mut replacement = String::new();
                    replacement.push(ch);
                    f.text.replace_range(lo_byte..hi_byte, &replacement);
                    f.caret = lo + 1;
                    return;
                }
                let byte_idx = f
                    .text
                    .char_indices()
                    .nth(f.caret)
                    .map(|(i, _)| i)
                    .unwrap_or(f.text.len());
                f.text.insert(byte_idx, ch);
                f.caret += 1;
            }
        }

        fn field_text(&self, id: &str) -> &str {
            &self.fields[id].text
        }

        fn flush_async_chars(&mut self) {
            let queued = std::mem::take(&mut self.pending_async_chars);
            for ch in queued {
                self.insert_char_into_focused(ch);
            }
        }
    }

    impl AssistiveBackend for MockDesktop {
        fn focused_element(&mut self) -> Result<Option<AccessibleElement>> {
            Ok(self
                .focused
                .as_ref()
                .and_then(|id| self.fields.get(id))
                .map(|f| f.to_accessible(true)))
        }

        fn element_at(&mut self, x: f64, y: f64) -> Result<Option<AccessibleElement>> {
            let mut hit = None;
            for id in self.z_order.iter().rev() {
                if let Some(f) = self.fields.get(id) {
                    if f.bounds.contains(x, y) {
                        let focused = self.focused.as_deref() == Some(id.as_str());
                        hit = Some(f.to_accessible(focused));
                        break;
                    }
                }
            }
            if let Some(mut hook) = self.on_element_at.take() {
                hook(self);
            }
            Ok(hit)
        }

        fn accessibility_tree(&mut self, _max_depth: usize) -> Result<Vec<AccessibleNode>> {
            let children = self
                .z_order
                .iter()
                .filter_map(|id| self.fields.get(id))
                .map(|f| AccessibleNode {
                    element: f.to_accessible(self.focused.as_deref() == Some(f.id.as_str())),
                    children: Vec::new(),
                })
                .collect();
            Ok(vec![AccessibleNode {
                element: AccessibleElement::new(
                    ElementId("win_main".into()),
                    ElementRole::Window,
                    "TestForm",
                    Some("TestForm".into()),
                    Some(Rect { x: 0.0, y: 0.0, width: 640.0, height: 480.0 }),
                    false,
                    false,
                    true,
                    None,
                    TextValue::Absent,
                ),
                children,
            }])
        }

        fn activity_snapshot(&mut self) -> Result<ActivitySnapshot> {
            Ok(ActivitySnapshot {
                human_input_epoch: self.human_input_epoch,
                focus_generation: self.focus_generation,
                pointer: (!self.pointer_unavailable).then_some(self.pointer),
            })
        }

        fn key_down(&mut self, key: VirtualKey) -> Result<()> {
            self.events.push(EmittedEvent::KeyDown(key));
            self.key_down_count += 1;
            let idx = self.key_down_count;
            if let Some(mut hook) = self.on_key_down.remove(&idx) {
                hook(self);
            }
            Ok(())
        }

        fn key_up(&mut self, key: VirtualKey) -> Result<()> {
            self.events.push(EmittedEvent::KeyUp(key));
            if let VirtualKey::Char(c) = key {
                let shift_held = self.events.iter().rev().find_map(|e| match e {
                    EmittedEvent::KeyDown(VirtualKey::Shift) => Some(true),
                    EmittedEvent::KeyUp(VirtualKey::Shift) => Some(false),
                    _ => None,
                }) == Some(true);
                let out = if shift_held { c.to_ascii_uppercase() } else { c };
                self.insert_char_into_focused(out);
            }
            Ok(())
        }

        fn type_char(&mut self, ch: char) -> Result<()> {
            self.events.push(EmittedEvent::Char(ch));
            if self.async_char_delivery {
                self.pending_async_chars.push(ch);
            } else {
                self.insert_char_into_focused(ch);
            }
            Ok(())
        }

        fn mouse_move(&mut self, x: f64, y: f64) -> Result<()> {
            if !self.stale_pointer_on_move {
                self.pointer = (x, y);
            }
            self.events.push(EmittedEvent::MouseMove(x, y));
            self.mouse_move_count += 1;
            let idx = self.mouse_move_count;
            if let Some(mut hook) = self.on_mouse_move.remove(&idx) {
                hook(self);
            }
            Ok(())
        }

        fn mouse_down(&mut self, button: MouseButton) -> Result<()> {
            self.events.push(EmittedEvent::MouseDown(button));
            Ok(())
        }

        fn mouse_up(&mut self, button: MouseButton) -> Result<()> {
            self.events.push(EmittedEvent::MouseUp(button));
            Ok(())
        }

        fn sleep(&mut self, _duration: Duration) {
            self.sleep_count += 1;
            if self.async_char_delivery && !self.drop_async_chars {
                self.flush_async_chars();
            }
            let idx = self.sleep_count;
            if let Some(mut hook) = self.on_sleep.remove(&idx) {
                hook(self);
            }
        }
    }

    fn fast_config() -> DeskConfig {
        DeskConfig {
            inter_key_delay: Duration::from_millis(1),
            pointer_step_delay: Duration::from_millis(1),
            pointer_steps: 4,
            pointer_yield_deadzone_px: 6.0,
            allow_password_typing: false,
            chord_ascii_uppercase: false,
        }
    }

    #[test]
    fn password_field_value_is_always_redacted_by_construction() {
        let mut desktop = MockDesktop::two_field_form();
        desktop.set_focus(Some("secret_pw"));
        let el = desktop.focused_element().unwrap().unwrap();
        assert_eq!(el.role, ElementRole::PasswordField);
        assert_eq!(el.value(), &TextValue::Redacted);
    }

    #[test]
    fn type_at_caret_never_clicks_and_types_where_human_left_caret() {
        let mut desk = AssistiveDesk::new(MockDesktop::two_field_form(), fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("world!", None, &cancel).unwrap();
        assert_eq!(
            outcome,
            TypeOutcome::Completed {
                typed: "world!".into(),
                element: ElementId("field_a".into()),
                final_caret: Some(CaretSelection { caret: 12, anchor: None }),
                observed_settled: true,
            }
        );
        assert_eq!(desk.backend().field_text("field_a"), "hello world!");
        assert_eq!(desk.backend().field_text("field_b"), "");
        assert!(
            !desk
                .backend()
                .events
                .iter()
                .any(|e| matches!(e, EmittedEvent::MouseDown(_) | EmittedEvent::MouseMove(_, _))),
            "type_at_caret must never move or click the mouse"
        );
    }

    #[test]
    fn mid_word_focus_steal_to_field_b_yields_with_zero_leaks_and_leaves_focus_on_b() {
        let mut mock = MockDesktop::two_field_form();
        mock.on_sleep.insert(
            6,
            Box::new(|d| {
                d.human_click_field("field_b");
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("CooperativeInput", None, &cancel).unwrap();
        match outcome {
            TypeOutcome::Yielded {
                reason,
                typed,
                remaining,
                current_focus,
                released_keys,
            } => {
                assert!(matches!(reason, YieldReason::HumanInput { .. }));
                assert_eq!(typed, "Cooper");
                assert_eq!(remaining, "ativeInput");
                assert_eq!(
                    current_focus.as_ref().map(|e| e.id.as_str()),
                    Some("field_b")
                );
                assert!(released_keys.is_empty());
            }
            other => panic!("expected Yielded, got {other:?}"),
        }
        assert_eq!(desk.backend().field_text("field_a"), "hello Cooper");
        assert_eq!(desk.backend().field_text("field_b"), "");
        assert_eq!(desk.backend().focused.as_deref(), Some("field_b"));
    }

    #[test]
    fn focus_round_trip_a_to_b_to_a_with_zero_pointer_move_still_yields_and_allows_fresh_action() {
        // Round-trip focus control: A -> B -> A between char 1 and char 2 with
        // zero pointer displacement and even zero physical human_input_epoch bump.
        let mut mock = MockDesktop::two_field_form();
        mock.on_sleep.insert(
            1,
            Box::new(|d| {
                d.set_focus(Some("field_b"));
                d.set_focus(Some("field_a"));
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("Abcdef", None, &cancel).unwrap();
        match outcome {
            TypeOutcome::Yielded {
                reason,
                typed,
                remaining,
                current_focus,
                ..
            } => {
                assert_eq!(
                    reason,
                    YieldReason::FocusTransitionObserved {
                        start_generation: 1,
                        observed_generation: 3,
                        current_focus: Some(ElementId("field_a".into())),
                    }
                );
                assert_eq!(typed, "A");
                assert_eq!(remaining, "bcdef");
                assert_eq!(
                    current_focus.as_ref().map(|e| e.id.as_str()),
                    Some("field_a")
                );
            }
            other => panic!("expected FocusTransitionObserved yield, got {other:?}"),
        }
        assert_eq!(desk.backend().field_text("field_a"), "hello A");
        assert_eq!(desk.backend().field_text("field_b"), "");

        // A fresh explicit action after the pause still succeeds cleanly.
        let resumed = desk.type_at_caret("bcdef", None, &cancel).unwrap();
        assert!(matches!(resumed, TypeOutcome::Completed { .. }));
        assert_eq!(desk.backend().field_text("field_a"), "hello Abcdef");
        assert_eq!(desk.backend().field_text("field_b"), "");
    }

    #[test]
    fn caret_move_inside_field_a_alone_yields_without_typing_at_wrong_offset() {
        // Caret-move control: human moves caret inside Field A alone,
        // with focus staying on Field A and zero pointer movement.
        let mut mock = MockDesktop::two_field_form();
        mock.on_sleep.insert(
            2,
            Box::new(|d| {
                d.fields.get_mut("field_a").unwrap().caret = 2;
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("world", None, &cancel).unwrap();
        match outcome {
            TypeOutcome::Yielded {
                reason,
                typed,
                remaining,
                ..
            } => {
                assert_eq!(
                    reason,
                    YieldReason::CaretMoved {
                        expected: CaretSelection { caret: 8, anchor: None },
                        observed: Some(CaretSelection { caret: 2, anchor: None }),
                    }
                );
                assert_eq!(typed, "wo");
                assert_eq!(remaining, "rld");
            }
            other => panic!("expected CaretMoved yield, got {other:?}"),
        }
        assert_eq!(desk.backend().field_text("field_a"), "hello wo");
        assert_eq!(desk.backend().fields["field_a"].caret, 2);
    }

    #[test]
    fn mid_chord_interrupt_releases_only_agent_held_modifiers_and_leaves_human_modifiers_alone() {
        let mut mock = MockDesktop::two_field_form();
        mock.human_held_keys.push(VirtualKey::Meta);
        mock.on_key_down.insert(
            1,
            Box::new(|d| {
                d.human_click_field("field_b");
            }),
        );
        let mut cfg = fast_config();
        cfg.chord_ascii_uppercase = true;
        let mut desk = AssistiveDesk::new(mock, cfg);
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("Foo", None, &cancel).unwrap();
        match outcome {
            TypeOutcome::Yielded {
                typed,
                remaining,
                released_keys,
                ..
            } => {
                assert_eq!(typed, "");
                assert_eq!(remaining, "Foo");
                assert_eq!(released_keys, vec![VirtualKey::Shift]);
            }
            other => panic!("expected Yielded, got {other:?}"),
        }
        assert_eq!(desk.backend().field_text("field_a"), "hello ");
        assert_eq!(desk.backend().field_text("field_b"), "");
        assert_eq!(
            desk.backend().events,
            vec![
                EmittedEvent::KeyDown(VirtualKey::Shift),
                EmittedEvent::KeyUp(VirtualKey::Shift),
            ],
            "must release own Shift and never emit KeyUp for human's Meta"
        );
    }

    #[test]
    fn panic_or_drop_mid_chord_releases_all_agent_held_keys_and_buttons() {
        let mut mock = MockDesktop::two_field_form();
        {
            let mut guard = HeldInputGuard::new(&mut mock);
            guard.press_key(VirtualKey::Control).unwrap();
            guard.press_key(VirtualKey::Shift).unwrap();
            guard.press_button(MouseButton::Left).unwrap();
        }
        assert_eq!(
            mock.events,
            vec![
                EmittedEvent::KeyDown(VirtualKey::Control),
                EmittedEvent::KeyDown(VirtualKey::Shift),
                EmittedEvent::MouseDown(MouseButton::Left),
                EmittedEvent::MouseUp(MouseButton::Left),
                EmittedEvent::KeyUp(VirtualKey::Shift),
                EmittedEvent::KeyUp(VirtualKey::Control),
            ]
        );
    }

    #[test]
    fn pointer_nudge_during_glide_yields_immediately_without_clicking() {
        let mut mock = MockDesktop::two_field_form();
        mock.on_mouse_move.insert(
            2,
            Box::new(|d| {
                d.pointer = (d.pointer.0 + 40.0, d.pointer.1);
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk
            .click_element(
                &ElementId("save_btn".into()),
                Some(&ElementRole::Button),
                MouseButton::Left,
                &cancel,
            )
            .unwrap();
        match outcome {
            ClickOutcome::Yielded {
                reason,
                clicks_emitted,
                ..
            } => {
                assert!(matches!(reason, YieldReason::HumanPointerMoved { .. }));
                assert_eq!(clicks_emitted, 0);
            }
            other => panic!("expected Yielded on pointer nudge, got {other:?}"),
        }
        assert!(
            !desk
                .backend()
                .events
                .iter()
                .any(|e| matches!(e, EmittedEvent::MouseDown(_)))
        );
    }

    #[test]
    fn pre_click_identity_guard_aborts_with_zero_clicks_on_same_rect_modal_swap() {
        let mut mock = MockDesktop::two_field_form();
        mock.on_mouse_move.insert(
            4,
            Box::new(|d| {
                d.fields.insert(
                    "delete_modal_btn".into(),
                    MockField {
                        id: ElementId("delete_modal_btn".into()),
                        role: ElementRole::Button,
                        name: "Delete Everything".into(),
                        bounds: Rect { x: 20.0, y: 180.0, width: 120.0, height: 36.0 },
                        editable: false,
                        text: "Delete Everything".into(),
                        caret: 0,
                        anchor: None,
                    },
                );
                d.z_order.push("delete_modal_btn".into());
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk
            .click_element(
                &ElementId("save_btn".into()),
                Some(&ElementRole::Button),
                MouseButton::Left,
                &cancel,
            )
            .unwrap();
        match outcome {
            ClickOutcome::Yielded {
                reason,
                clicks_emitted,
                ..
            } => {
                assert_eq!(
                    reason,
                    YieldReason::ElementDisappearedOrReplaced {
                        expected: ElementId("save_btn".into()),
                        observed: Some(ElementId("delete_modal_btn".into())),
                    }
                );
                assert_eq!(clicks_emitted, 0);
            }
            other => panic!("expected ElementDisappearedOrReplaced yield, got {other:?}"),
        }
        assert!(
            !desk
                .backend()
                .events
                .iter()
                .any(|e| matches!(e, EmittedEvent::MouseDown(_)))
        );
    }

    #[test]
    fn password_field_typing_refused_by_default_with_zero_keystrokes() {
        let mut mock = MockDesktop::two_field_form();
        mock.set_focus(Some("secret_pw"));
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("1234", None, &cancel).unwrap();
        assert!(matches!(
            outcome,
            TypeOutcome::Refused {
                reason: YieldReason::PasswordFieldRefused { .. },
                ..
            }
        ));
        assert!(desk.backend().events.is_empty());
    }

    #[test]
    fn unicode_umlauts_type_cleanly_and_track_real_caret_advances() {
        let mut desk = AssistiveDesk::new(MockDesktop::two_field_form(), fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk
            .type_at_caret("Übersicht Straße €", None, &cancel)
            .unwrap();
        assert_eq!(
            outcome,
            TypeOutcome::Completed {
                typed: "Übersicht Straße €".into(),
                element: ElementId("field_a".into()),
                final_caret: Some(CaretSelection { caret: 24, anchor: None }),
                observed_settled: true,
            }
        );
        assert_eq!(
            desk.backend().field_text("field_a"),
            "hello Übersicht Straße €"
        );
    }

    #[test]
    fn press_chord_interrupted_between_modifiers_releases_all_modifiers_in_lifo_order() {
        let mut mock = MockDesktop::two_field_form();
        mock.on_key_down.insert(
            2,
            Box::new(|d| {
                d.human_click_field("field_b");
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk
            .press_chord(
                &[VirtualKey::Control, VirtualKey::Shift],
                VirtualKey::Char('v'),
                Some(&ElementId("field_a".into())),
                &cancel,
            )
            .unwrap();
        match outcome {
            ChordOutcome::Yielded {
                key_emitted,
                released_keys,
                ..
            } => {
                assert!(!key_emitted);
                assert_eq!(released_keys, vec![VirtualKey::Shift, VirtualKey::Control]);
            }
            other => panic!("expected Yielded, got {other:?}"),
        }
        assert_eq!(
            desk.backend().events,
            vec![
                EmittedEvent::KeyDown(VirtualKey::Control),
                EmittedEvent::KeyDown(VirtualKey::Shift),
                EmittedEvent::KeyUp(VirtualKey::Shift),
                EmittedEvent::KeyUp(VirtualKey::Control),
            ]
        );
    }

    #[test]
    fn async_delayed_caret_update_during_sleep_completes_without_false_caret_moved_yield() {
        // Models asynchronous virtual keyboard delivery (e.g. macOS CGEventPost):
        // `type_char` queues the character without immediately updating the widget's
        // accessibility caret; the target app applies the queued character during `sleep`.
        let mut mock = MockDesktop::two_field_form();
        mock.async_char_delivery = true;
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("async!", None, &cancel).unwrap();
        assert_eq!(
            outcome,
            TypeOutcome::Completed {
                typed: "async!".into(),
                element: ElementId("field_a".into()),
                final_caret: Some(CaretSelection { caret: 11, anchor: None }),
                observed_settled: false,
            }
        );
        // Drain final queued character as target app finishes processing.
        desk.backend_mut().flush_async_chars();
        assert_eq!(desk.backend().field_text("field_a"), "hello async!");
        assert_eq!(desk.backend().fields["field_a"].caret, 12);

        // Single final character under async delivery also distinguishes posted from observed.
        let single = desk.type_at_caret("?", None, &cancel).unwrap();
        assert_eq!(
            single,
            TypeOutcome::Completed {
                typed: "?".into(),
                element: ElementId("field_a".into()),
                final_caret: Some(CaretSelection { caret: 12, anchor: None }),
                observed_settled: false,
            }
        );
        desk.backend_mut().flush_async_chars();
        assert_eq!(desk.backend().field_text("field_a"), "hello async!?");
    }

    #[test]
    fn landed_edit_with_human_caret_move_back_to_old_offset_yields_caret_moved() {
        // Start at offset 6 ("hello "), type 'x', 'x' lands ("hello x") and
        // human moves caret back to offset 6 before 'y': value grew while
        // caret did not advance -> CaretMoved, never emits 'y'.
        let mut mock = MockDesktop::two_field_form();
        mock.async_char_delivery = true;
        mock.on_sleep.insert(
            1,
            Box::new(|d| {
                // flush_async_chars already ran in sleep -> text is "hello x", caret is 7;
                // human moves caret back to 6.
                d.fields.get_mut("field_a").unwrap().caret = 6;
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("xy", None, &cancel).unwrap();
        match outcome {
            TypeOutcome::Yielded {
                reason: YieldReason::CaretMoved { expected, observed },
                typed,
                remaining,
                ..
            } => {
                assert_eq!(expected, CaretSelection { caret: 7, anchor: None });
                assert_eq!(observed, Some(CaretSelection { caret: 6, anchor: None }));
                assert_eq!(typed, "x");
                assert_eq!(remaining, "y");
            }
            other => panic!("expected CaretMoved when value grew but caret stayed at 6, got {other:?}"),
        }
        assert_eq!(desk.backend().field_text("field_a"), "hello x");
    }

    #[test]
    fn unsettled_edit_still_pending_before_next_char_yields_unsettled_edit() {
        // If posted 'x' still has not settled in accessibility before 'y'
        // (neither caret nor text updated), yield UnsettledEdit rather than
        // sending 'y' into an ambiguous state.
        let mut mock = MockDesktop::two_field_form();
        mock.async_char_delivery = true;
        mock.drop_async_chars = true;
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("xy", None, &cancel).unwrap();
        match outcome {
            TypeOutcome::Yielded {
                reason: YieldReason::UnsettledEdit { expected_caret, observed_caret },
                typed,
                remaining,
                ..
            } => {
                assert_eq!(expected_caret, CaretSelection { caret: 7, anchor: None });
                assert_eq!(observed_caret, Some(CaretSelection { caret: 6, anchor: None }));
                assert_eq!(typed, "x");
                assert_eq!(remaining, "y");
            }
            other => panic!("expected UnsettledEdit, got {other:?}"),
        }
    }

    #[test]
    fn human_input_epoch_wins_even_when_caret_ends_at_expected_offset() {
        let mut mock = MockDesktop::two_field_form();
        mock.on_sleep.insert(
            1,
            Box::new(|d| {
                // Physical human input occurs while caret still sits at expected offset 7.
                d.human_input_epoch += 1;
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("xy", None, &cancel).unwrap();
        match outcome {
            TypeOutcome::Yielded {
                reason: YieldReason::HumanInput { start_epoch: 0, observed_epoch: 1 },
                typed,
                remaining,
                ..
            } => {
                assert_eq!(typed, "x");
                assert_eq!(remaining, "y");
            }
            other => panic!("expected HumanInput to win at expected caret, got {other:?}"),
        }
    }

    #[test]
    fn pointer_move_during_element_at_arrival_check_yields_with_zero_presses() {
        // Human moves the pointer while the pre-click element_at(tx, ty) IPC is
        // in flight: core re-checks pointer/activity after element_at and
        // aborts with zero mouse presses.
        let mut mock = MockDesktop::two_field_form();
        mock.on_element_at = Some(Box::new(|d| {
            d.pointer = (d.pointer.0 + 35.0, d.pointer.1);
        }));
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk
            .click_element(
                &ElementId("save_btn".into()),
                Some(&ElementRole::Button),
                MouseButton::Left,
                &cancel,
            )
            .unwrap();
        match outcome {
            ClickOutcome::Yielded {
                reason: YieldReason::HumanPointerMoved { .. },
                clicks_emitted,
                ..
            } => {
                assert_eq!(clicks_emitted, 0);
            }
            other => panic!("expected HumanPointerMoved after element_at, got {other:?}"),
        }
        assert!(
            !desk
                .backend()
                .events
                .iter()
                .any(|e| matches!(e, EmittedEvent::MouseDown(_)))
        );
    }

    #[test]
    fn async_delayed_caret_update_still_yields_when_human_moves_caret_outside_pending_window() {
        let mut mock = MockDesktop::two_field_form();
        mock.async_char_delivery = true;
        mock.on_sleep.insert(
            2,
            Box::new(|d| {
                // Queued own edits settle, then human jumps caret back to offset 1.
                d.flush_async_chars();
                d.fields.get_mut("field_a").unwrap().caret = 1;
            }),
        );
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("world", None, &cancel).unwrap();
        match outcome {
            TypeOutcome::Yielded {
                reason: YieldReason::CaretMoved { observed, .. },
                typed,
                remaining,
                ..
            } => {
                assert_eq!(observed, Some(CaretSelection { caret: 1, anchor: None }));
                assert_eq!(typed, "wo");
                assert_eq!(remaining, "rld");
            }
            other => panic!("expected CaretMoved under async delivery, got {other:?}"),
        }
        assert_eq!(desk.backend().field_text("field_a"), "hello wo");
    }

    #[test]
    fn selection_replacement_with_same_text_and_numeric_caret_settles_on_selection_collapse() {
        // Start with "a" selected (anchor 0, caret 1) and asynchronously type "ab":
        // replacing the selection with 'a' leaves both plain text ("a") and numeric
        // caret (1) unchanged — only the selection collapses (anchor Some(0) -> None).
        let mut mock = MockDesktop::two_field_form();
        mock.async_char_delivery = true;
        {
            let f = mock.fields.get_mut("field_a").unwrap();
            f.text = "a".into();
            f.anchor = Some(0);
            f.caret = 1;
        }
        let mut desk = AssistiveDesk::new(mock, fast_config());
        let cancel = AtomicBool::new(false);
        let outcome = desk.type_at_caret("ab", None, &cancel).unwrap();
        assert_eq!(
            outcome,
            TypeOutcome::Completed {
                typed: "ab".into(),
                element: ElementId("field_a".into()),
                final_caret: Some(CaretSelection { caret: 1, anchor: None }),
                observed_settled: false,
            }
        );
        desk.backend_mut().flush_async_chars();
        assert_eq!(desk.backend().field_text("field_a"), "ab");
        assert_eq!(desk.backend().fields["field_a"].caret, 2);
        assert_eq!(desk.backend().fields["field_a"].anchor, None);
    }

    #[test]
    fn stale_prev_pointer_at_arrival_with_single_step_yields_with_zero_presses() {
        // With pointer_steps=1, if the observed OS cursor stays at the stale
        // start point over another control after mouse_move(tx, ty), arrival
        // must refuse to click rather than letting tested target and cursor disagree.
        let mut mock = MockDesktop::two_field_form();
        mock.stale_pointer_on_move = true;
        let mut cfg = fast_config();
        cfg.pointer_steps = 1;
        let mut desk = AssistiveDesk::new(mock, cfg);
        let cancel = AtomicBool::new(false);
        let outcome = desk
            .click_element(
                &ElementId("save_btn".into()),
                Some(&ElementRole::Button),
                MouseButton::Left,
                &cancel,
            )
            .unwrap();
        match outcome {
            ClickOutcome::Yielded {
                reason: YieldReason::HumanPointerMoved { .. },
                clicks_emitted,
                ..
            } => {
                assert_eq!(clicks_emitted, 0);
            }
            other => panic!("expected HumanPointerMoved on stale arrival pointer, got {other:?}"),
        }
        assert!(
            !desk
                .backend()
                .events
                .iter()
                .any(|e| matches!(e, EmittedEvent::MouseDown(_)))
        );
    }

    #[test]
    fn missing_pointer_at_arrival_yields_without_mouse_down() {
        let mut mock = MockDesktop::two_field_form();
        mock.on_sleep
            .insert(1, Box::new(|d| d.pointer_unavailable = true));
        assert_missing_pointer_yields_without_mouse_down(mock);
    }

    #[test]
    fn missing_pointer_after_element_at_yields_without_mouse_down() {
        let mut mock = MockDesktop::two_field_form();
        mock.on_element_at = Some(Box::new(|d| d.pointer_unavailable = true));
        assert_missing_pointer_yields_without_mouse_down(mock);
    }

    fn assert_missing_pointer_yields_without_mouse_down(mock: MockDesktop) {
        let mut config = fast_config();
        config.pointer_steps = 1;
        let mut desk = AssistiveDesk::new(mock, config);
        let outcome = desk
            .click_element(
                &ElementId("save_btn".into()),
                Some(&ElementRole::Button),
                MouseButton::Left,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(
            matches!(outcome, ClickOutcome::Yielded {
                reason: YieldReason::PointerUnavailable { expected: (80.0, 198.0) },
                clicks_emitted: 0,
                ..
            }),
            "{outcome:?}"
        );
        assert_eq!(desk.backend().human_input_epoch, 0);
        assert!(!desk.backend().events.iter().any(|e| matches!(e, EmittedEvent::MouseDown(_))));
    }
}
