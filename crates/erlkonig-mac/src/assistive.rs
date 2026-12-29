//! macOS Accessibility (`AXUIElement`) + virtual input (`CGEvent`) + passive
//! human-input yield (`CGEventTap`) backend.
//!
//! Uses only Apple system frameworks (`ApplicationServices`, `CoreGraphics`,
//! `CoreFoundation`) and zero new Cargo dependencies. Every virtual keyboard
//! and mouse event emitted by this backend is tagged with
//! `OUR_VIRTUAL_EVENT_TAG` in `kCGEventSourceUserData` so the passive
//! listen-only `CGEventTap` distinguishes physical human input from our own
//! virtual events.
//!
//! Password invariant: when `kAXRoleAttribute == "AXSecureTextField"`,
//! `kAXValueAttribute` is never queried and `AccessibleElement` carries
//! `TextValue::Redacted`.

#![allow(dead_code)]

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, anyhow, bail};
use erlkonig_core::assistive::{
    AccessibleElement, AccessibleNode, ActivitySnapshot, AssistiveBackend, CaretSelection,
    ElementId, ElementRole, MouseButton, Rect, TextValue, VirtualKey,
};

/// ASCII tag `"ERLKASST"` placed in `kCGEventSourceUserData` on every virtual
/// `CGEvent` we emit so our passive tap never confuses our own events with
/// physical human input.
pub const OUR_VIRTUAL_EVENT_TAG: i64 = 0x4552_4C4B_4153_5354;

const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_SESSION_EVENT_TAP: u32 = 1;
const K_CG_TAIL_APPEND_EVENT_TAP: u32 = 1;
const K_CG_EVENT_TAP_OPTION_LISTEN_ONLY: u32 = 1;

const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const K_CG_EVENT_KEY_DOWN: u32 = 10;
const K_CG_EVENT_KEY_UP: u32 = 11;
const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 0x0010_0000;

const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;

const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;
const K_AX_VALUE_CFRANGE_TYPE: u32 = 4;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct CFRange {
    location: isize,
    length: isize,
}

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFArrayRef = *const c_void;
type AXUIElementRef = *const c_void;
type AXObserverRef = *mut c_void;
type CGEventRef = *mut c_void;
type CGEventSourceRef = *const c_void;
type CFMachPortRef = *mut c_void;
type CFRunLoopSourceRef = *mut c_void;
type CFRunLoopRef = *mut c_void;

type AXObserverCallback = unsafe extern "C" fn(
    observer: AXObserverRef,
    element: AXUIElementRef,
    notification: CFStringRef,
    refcon: *mut c_void,
);

type CGEventTapCallBack = unsafe extern "C" fn(
    proxy: *mut c_void,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: CFTypeRef);
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFEqual(a: CFTypeRef, b: CFTypeRef) -> u8;
    fn CFHash(cf: CFTypeRef) -> usize;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(b: CFTypeRef) -> u8;
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_rep: u8,
    ) -> CFStringRef;
    fn CFStringGetLength(s: CFStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        s: CFStringRef,
        buffer: *mut u8,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: isize) -> CFTypeRef;
    fn CFMachPortCreateRunLoopSource(
        allocator: CFTypeRef,
        port: CFMachPortRef,
        order: isize,
    ) -> CFRunLoopSourceRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: CFRunLoopRef);
    static kCFRunLoopCommonModes: CFStringRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: CFStringRef,
        settable: *mut u8,
    ) -> i32;
    fn AXUIElementCopyElementAtPosition(
        application: AXUIElementRef,
        x: f32,
        y: f32,
        element: *mut AXUIElementRef,
    ) -> i32;
    fn AXValueGetValue(value: CFTypeRef, value_type: u32, value_ptr: *mut c_void) -> u8;
    fn AXObserverCreate(
        application: i32,
        callback: AXObserverCallback,
        out_observer: *mut AXObserverRef,
    ) -> i32;
    fn AXObserverAddNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
        refcon: *mut c_void,
    ) -> i32;
    fn AXObserverRemoveNotification(
        observer: AXObserverRef,
        element: AXUIElementRef,
        notification: CFStringRef,
    ) -> i32;
    fn AXObserverGetRunLoopSource(observer: AXObserverRef) -> CFRunLoopSourceRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
    fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    fn CGEventPost(tap: u32, event: CGEventRef);
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
}

/// Owned CoreFoundation reference that guarantees `CFRelease` on drop.
struct CfPtr(NonNull<c_void>);

impl CfPtr {
    unsafe fn from_create(raw: CFTypeRef) -> Option<Self> {
        NonNull::new(raw as *mut c_void).map(Self)
    }

    unsafe fn from_get_retained(raw: CFTypeRef) -> Option<Self> {
        if raw.is_null() {
            return None;
        }
        unsafe { CFRetain(raw) };
        NonNull::new(raw as *mut c_void).map(Self)
    }

    fn as_ptr(&self) -> CFTypeRef {
        self.0.as_ptr() as CFTypeRef
    }
}

impl Drop for CfPtr {
    fn drop(&mut self) {
        unsafe { CFRelease(self.as_ptr()) };
    }
}

fn cf_string(s: &str) -> Option<CfPtr> {
    unsafe {
        let raw = CFStringCreateWithBytes(
            ptr::null(),
            s.as_ptr(),
            s.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
            0,
        );
        CfPtr::from_create(raw)
    }
}

fn cf_to_string(ptr: CFTypeRef) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe {
        if CFGetTypeID(ptr) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(ptr);
        let cap = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
        if cap <= 0 {
            return None;
        }
        let mut buf = vec![0u8; cap as usize];
        if CFStringGetCString(ptr, buf.as_mut_ptr(), cap, K_CF_STRING_ENCODING_UTF8) == 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8(buf[..nul].to_vec()).ok()
    }
}

fn ax_copy_attr(el: AXUIElementRef, attr: &str) -> Option<CfPtr> {
    let key = cf_string(attr)?;
    let mut out: CFTypeRef = ptr::null();
    let err = unsafe { AXUIElementCopyAttributeValue(el, key.as_ptr(), &mut out) };
    if err != 0 || out.is_null() {
        return None;
    }
    unsafe { CfPtr::from_create(out) }
}

fn ax_string_attr(el: AXUIElementRef, attr: &str) -> Option<String> {
    let val = ax_copy_attr(el, attr)?;
    cf_to_string(val.as_ptr())
}

fn ax_bool_attr(el: AXUIElementRef, attr: &str) -> Option<bool> {
    let val = ax_copy_attr(el, attr)?;
    unsafe {
        if CFGetTypeID(val.as_ptr()) != CFBooleanGetTypeID() {
            return None;
        }
        Some(CFBooleanGetValue(val.as_ptr()) != 0)
    }
}

fn ax_is_settable(el: AXUIElementRef, attr: &str) -> bool {
    let Some(key) = cf_string(attr) else {
        return false;
    };
    let mut settable: u8 = 0;
    let err = unsafe { AXUIElementIsAttributeSettable(el, key.as_ptr(), &mut settable) };
    err == 0 && settable != 0
}

fn ax_bounds(el: AXUIElementRef) -> Option<Rect> {
    let pos_val = ax_copy_attr(el, "AXPosition")?;
    let size_val = ax_copy_attr(el, "AXSize")?;
    let mut pt = CGPoint::default();
    let mut sz = CGSize::default();
    let ok_pt = unsafe {
        AXValueGetValue(
            pos_val.as_ptr(),
            K_AX_VALUE_CGPOINT_TYPE,
            (&mut pt as *mut CGPoint).cast(),
        ) != 0
    };
    let ok_sz = unsafe {
        AXValueGetValue(
            size_val.as_ptr(),
            K_AX_VALUE_CGSIZE_TYPE,
            (&mut sz as *mut CGSize).cast(),
        ) != 0
    };
    if !ok_pt || !ok_sz {
        return None;
    }
    let rect = Rect {
        x: pt.x,
        y: pt.y,
        width: sz.width,
        height: sz.height,
    };
    rect.is_valid().then_some(rect)
}

fn ax_caret(el: AXUIElementRef) -> Option<CaretSelection> {
    let range_val = ax_copy_attr(el, "AXSelectedTextRange")?;
    let mut r = CFRange::default();
    let ok = unsafe {
        AXValueGetValue(
            range_val.as_ptr(),
            K_AX_VALUE_CFRANGE_TYPE,
            (&mut r as *mut CFRange).cast(),
        ) != 0
    };
    if !ok || r.location < 0 || r.length < 0 {
        return None;
    }
    let start = r.location as usize;
    let len = r.length as usize;
    Some(CaretSelection {
        caret: start + len,
        anchor: (len > 0).then_some(start),
    })
}

/// Normalize a macOS Accessibility role/subrole pair into `ElementRole`.
pub fn map_ax_role(role: &str, subrole: Option<&str>) -> ElementRole {
    if subrole == Some("AXSecureTextField") || role == "AXSecureTextField" {
        return ElementRole::PasswordField;
    }
    match role {
        "AXWindow" | "AXSheet" | "AXDialog" => ElementRole::Window,
        "AXTextField" | "AXSearchField" => ElementRole::TextField,
        "AXTextArea" | "AXWebArea" => ElementRole::TextArea,
        "AXButton" | "AXPopUpButton" => ElementRole::Button,
        "AXCheckBox" => ElementRole::CheckBox,
        "AXComboBox" => ElementRole::ComboBox,
        "AXLink" => ElementRole::Link,
        "AXMenuItem" => ElementRole::MenuItem,
        "AXStaticText" => ElementRole::Label,
        "AXGroup" | "AXScrollArea" | "AXSplitGroup" | "AXApplication" => ElementRole::Container,
        other => ElementRole::Other(other.to_owned()),
    }
}

/// Map logical `VirtualKey` to macOS virtual keycode (US ANSI hardware codes
/// for control keys; Unicode text uses `CGEventKeyboardSetUnicodeString` unless
/// a command/control/alt shortcut modifier is held, in which case `mac_ansi_char_keycode`
/// supplies the hardware keycode so `Cmd+C` never dispatches as `Cmd+A`).
pub fn mac_virtual_keycode(key: VirtualKey) -> Option<u16> {
    Some(match key {
        VirtualKey::Shift => 56,
        VirtualKey::Control => 59,
        VirtualKey::Alt => 58,
        VirtualKey::Meta => 55,
        VirtualKey::Enter => 36,
        VirtualKey::Tab => 48,
        VirtualKey::Backspace => 51,
        VirtualKey::Escape => 53,
        VirtualKey::Space => 49,
        VirtualKey::ArrowLeft => 123,
        VirtualKey::ArrowRight => 124,
        VirtualKey::ArrowDown => 125,
        VirtualKey::ArrowUp => 126,
        VirtualKey::Char(_) => return None,
    })
}

/// US ANSI hardware keycodes for ASCII letters and digits used in shortcut
/// chords (`Cmd+C`, `Cmd+V`, `Ctrl+Z`, etc.).
pub fn mac_ansi_char_keycode(ch: char) -> Option<u16> {
    Some(match ch.to_ascii_lowercase() {
        'a' => 0,
        's' => 1,
        'd' => 2,
        'f' => 3,
        'h' => 4,
        'g' => 5,
        'z' => 6,
        'x' => 7,
        'c' => 8,
        'v' => 9,
        'b' => 11,
        'q' => 12,
        'w' => 13,
        'e' => 14,
        'r' => 15,
        'y' => 16,
        't' => 17,
        '1' => 18,
        '2' => 19,
        '3' => 20,
        '4' => 21,
        '6' => 22,
        '5' => 23,
        '9' => 25,
        '7' => 26,
        '8' => 28,
        '0' => 29,
        'o' => 31,
        'u' => 32,
        'i' => 34,
        'p' => 35,
        'l' => 37,
        'j' => 38,
        'k' => 40,
        'n' => 45,
        'm' => 46,
        _ => return None,
    })
}

pub fn mac_modifier_flag(key: VirtualKey) -> u64 {
    match key {
        VirtualKey::Shift => K_CG_EVENT_FLAG_MASK_SHIFT,
        VirtualKey::Control => K_CG_EVENT_FLAG_MASK_CONTROL,
        VirtualKey::Alt => K_CG_EVENT_FLAG_MASK_ALTERNATE,
        VirtualKey::Meta => K_CG_EVENT_FLAG_MASK_COMMAND,
        _ => 0,
    }
}

/// Stable element ID derived from `CFHash(el)` and `AXRole` alone (deliberately
/// excluding mutable `AXTitle` / `AXPlaceholderValue` so typing the first
/// character into a field with placeholder text does not churn its `ElementId`).
fn ax_element_id(el: AXUIElementRef, role: &str) -> ElementId {
    let hash = unsafe { CFHash(el) };
    ElementId(format!("ax:{hash:016x}:{role}"))
}

fn read_ax_element(el: AXUIElementRef, app_name: Option<&str>, focused: bool) -> AccessibleElement {
    let role_raw = ax_string_attr(el, "AXRole").unwrap_or_default();
    let subrole_raw = ax_string_attr(el, "AXSubrole");
    let role = map_ax_role(&role_raw, subrole_raw.as_deref());
    let name = ax_string_attr(el, "AXTitle")
        .or_else(|| ax_string_attr(el, "AXDescription"))
        .or_else(|| ax_string_attr(el, "AXPlaceholderValue"))
        .unwrap_or_default();
    let enabled = ax_bool_attr(el, "AXEnabled").unwrap_or(true);
    let editable = matches!(
        role,
        ElementRole::TextField | ElementRole::TextArea | ElementRole::PasswordField
    ) && ax_is_settable(el, "AXValue");
    let bounds = ax_bounds(el);

    // Strictly skip AXValue reads on AXSecureTextField so password bytes never
    // cross Accessibility IPC into this process.
    let (caret, value) = if role == ElementRole::PasswordField {
        (None, TextValue::Redacted)
    } else {
        let caret = ax_caret(el);
        let value = ax_string_attr(el, "AXValue")
            .map(TextValue::Plain)
            .unwrap_or(TextValue::Absent);
        (caret, value)
    };

    AccessibleElement::new(
        ax_element_id(el, &role_raw),
        role,
        name,
        app_name.map(str::to_owned),
        bounds,
        focused,
        editable,
        enabled,
        caret,
        value,
    )
}

struct TapShared {
    human_input_epoch: AtomicU64,
    tap_port: std::sync::atomic::AtomicUsize,
}

unsafe extern "C" fn passive_tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef {
    if !user_info.is_null() {
        let shared = unsafe { &*(user_info as *const TapShared) };
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            // Re-enable the passive tap immediately so a timeout never silently
            // freezes `human_input_epoch`, and bump epoch conservatively so any
            // in-flight action yields instead of running blind through a gap.
            let raw_port = shared.tap_port.load(Ordering::Acquire) as CFMachPortRef;
            if !raw_port.is_null() {
                unsafe { CGEventTapEnable(raw_port, true) };
            }
            shared.human_input_epoch.fetch_add(1, Ordering::AcqRel);
            return event;
        }
        if !event.is_null() {
            let tag = unsafe { CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA) };
            if tag != OUR_VIRTUAL_EVENT_TAG {
                shared.human_input_epoch.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
    event
}

/// Passive listen-only `CGEventTap` watching physical human keyboard, pointer,
/// drag, and scroll activity while ignoring events tagged with `OUR_VIRTUAL_EVENT_TAG`.
pub struct HumanActivityTap {
    shared: Arc<TapShared>,
    run_loop: Arc<std::sync::Mutex<Option<usize>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HumanActivityTap {
    pub fn start() -> Result<Self> {
        let shared = Arc::new(TapShared {
            human_input_epoch: AtomicU64::new(0),
            tap_port: std::sync::atomic::AtomicUsize::new(0),
        });
        let run_loop = Arc::new(std::sync::Mutex::new(None));
        let shared_bg = Arc::clone(&shared);
        let rl_bg = Arc::clone(&run_loop);
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

        let thread = std::thread::Builder::new()
            .name("erlkonig-mac-human-tap".into())
            .spawn(move || {
                let mask: u64 = (1u64 << K_CG_EVENT_MOUSE_MOVED)
                    | (1u64 << K_CG_EVENT_LEFT_MOUSE_DOWN)
                    | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
                    | (1u64 << K_CG_EVENT_OTHER_MOUSE_DOWN)
                    | (1u64 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
                    | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
                    | (1u64 << K_CG_EVENT_OTHER_MOUSE_DRAGGED)
                    | (1u64 << K_CG_EVENT_KEY_DOWN)
                    | (1u64 << K_CG_EVENT_FLAGS_CHANGED)
                    | (1u64 << K_CG_EVENT_SCROLL_WHEEL);
                let user_ptr = Arc::as_ptr(&shared_bg) as *mut c_void;
                let tap = unsafe {
                    CGEventTapCreate(
                        K_CG_SESSION_EVENT_TAP,
                        K_CG_TAIL_APPEND_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_LISTEN_ONLY,
                        mask,
                        passive_tap_callback,
                        user_ptr,
                    )
                };
                if tap.is_null() {
                    let _ = tx.send(Err(anyhow!(
                        "CGEventTapCreate failed (Accessibility/Input Monitoring permission required)"
                    )));
                    return;
                }
                shared_bg.tap_port.store(tap as usize, Ordering::Release);
                let source = unsafe { CFMachPortCreateRunLoopSource(ptr::null(), tap, 0) };
                if source.is_null() {
                    shared_bg.tap_port.store(0, Ordering::Release);
                    unsafe { CFRelease(tap as CFTypeRef) };
                    let _ = tx.send(Err(anyhow!("CFMachPortCreateRunLoopSource failed")));
                    return;
                }
                let rl = unsafe { CFRunLoopGetCurrent() };
                if let Ok(mut slot) = rl_bg.lock() {
                    *slot = Some(rl as usize);
                }
                unsafe {
                    CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
                    CGEventTapEnable(tap, true);
                }
                let _ = tx.send(Ok(()));
                unsafe {
                    CFRunLoopRun();
                    shared_bg.tap_port.store(0, Ordering::Release);
                    CFRelease(source as CFTypeRef);
                    CFRelease(tap as CFTypeRef);
                }
            })?;

        rx.recv().map_err(|_| anyhow!("human tap thread exited"))??;
        Ok(Self {
            shared,
            run_loop,
            thread: Some(thread),
        })
    }

    pub fn epoch(&self) -> u64 {
        self.shared.human_input_epoch.load(Ordering::Acquire)
    }
}

impl Drop for HumanActivityTap {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.run_loop.lock() {
            if let Some(rl) = slot.take() {
                unsafe { CFRunLoopStop(rl as CFRunLoopRef) };
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct FocusObserverShared {
    focus_generation: Arc<AtomicU64>,
}

unsafe extern "C" fn ax_focus_callback(
    _observer: AXObserverRef,
    _element: AXUIElementRef,
    _notification: CFStringRef,
    refcon: *mut c_void,
) {
    if !refcon.is_null() {
        let shared = unsafe { &*(refcon as *const FocusObserverShared) };
        shared.focus_generation.fetch_add(1, Ordering::AcqRel);
    }
}

/// Asynchronous `AXObserver` attached to one application's PID for
/// `AXFocusedUIElementChanged`, incrementing `focus_generation` even on
/// programmatic intra-app `A -> B -> A` focus bounces between polls.
///
/// Scope note: observes focus transitions within the attached application PID;
/// cross-application activation round-trips entirely between polls without
/// physical input would additionally require an `NSWorkspace` activation observer.
pub struct AxFocusWatcher {
    pid: i32,
    shared: Arc<FocusObserverShared>,
    run_loop: Arc<std::sync::Mutex<Option<usize>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AxFocusWatcher {
    pub fn start(pid: i32, focus_generation: Arc<AtomicU64>) -> Result<Self> {
        let shared = Arc::new(FocusObserverShared { focus_generation });
        let run_loop = Arc::new(std::sync::Mutex::new(None));
        let shared_bg = Arc::clone(&shared);
        let rl_bg = Arc::clone(&run_loop);
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

        let thread = std::thread::Builder::new()
            .name(format!("erlkonig-mac-ax-focus-{pid}"))
            .spawn(move || {
                let mut obs: AXObserverRef = ptr::null_mut();
                let err = unsafe { AXObserverCreate(pid, ax_focus_callback, &mut obs) };
                if err != 0 || obs.is_null() {
                    let _ = tx.send(Err(anyhow!("AXObserverCreate({pid}) failed: {err}")));
                    return;
                }
                let app_el = unsafe { CfPtr::from_create(AXUIElementCreateApplication(pid)) };
                let Some(app_el) = app_el else {
                    unsafe { CFRelease(obs as CFTypeRef) };
                    let _ = tx.send(Err(anyhow!("AXUIElementCreateApplication({pid}) returned null")));
                    return;
                };
                let Some(notif) = cf_string("AXFocusedUIElementChanged") else {
                    unsafe { CFRelease(obs as CFTypeRef) };
                    let _ = tx.send(Err(anyhow!("CFString creation failed")));
                    return;
                };
                let refcon = Arc::as_ptr(&shared_bg) as *mut c_void;
                let add_err = unsafe {
                    AXObserverAddNotification(obs, app_el.as_ptr(), notif.as_ptr(), refcon)
                };
                if add_err != 0 {
                    unsafe { CFRelease(obs as CFTypeRef) };
                    let _ = tx.send(Err(anyhow!(
                        "AXObserverAddNotification(AXFocusedUIElementChanged) failed: {add_err}"
                    )));
                    return;
                }
                let src = unsafe { AXObserverGetRunLoopSource(obs) };
                if src.is_null() {
                    unsafe {
                        let _ = AXObserverRemoveNotification(obs, app_el.as_ptr(), notif.as_ptr());
                        CFRelease(obs as CFTypeRef);
                    }
                    let _ = tx.send(Err(anyhow!("AXObserverGetRunLoopSource returned null")));
                    return;
                }
                let rl = unsafe { CFRunLoopGetCurrent() };
                if let Ok(mut slot) = rl_bg.lock() {
                    *slot = Some(rl as usize);
                }
                unsafe { CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes) };
                let _ = tx.send(Ok(()));
                unsafe {
                    CFRunLoopRun();
                    let _ = AXObserverRemoveNotification(obs, app_el.as_ptr(), notif.as_ptr());
                    CFRelease(obs as CFTypeRef);
                }
            })?;

        rx.recv().map_err(|_| anyhow!("AX focus watcher thread exited"))??;
        Ok(Self {
            pid,
            shared,
            run_loop,
            thread: Some(thread),
        })
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }
}

impl Drop for AxFocusWatcher {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.run_loop.lock() {
            if let Some(rl) = slot.take() {
                unsafe { CFRunLoopStop(rl as CFRunLoopRef) };
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Live macOS cooperative assistive backend.
pub struct MacAssistiveBackend {
    system_wide: CfPtr,
    event_source: CfPtr,
    tap: Option<HumanActivityTap>,
    focus_generation: Arc<AtomicU64>,
    focus_watcher: Option<AxFocusWatcher>,
    held_flags: u64,
    last_focus_id: Option<ElementId>,
    last_virtual_pointer: CGPoint,
}

impl MacAssistiveBackend {
    /// Returns whether this process currently holds macOS Accessibility trust.
    pub fn is_trusted() -> bool {
        unsafe { AXIsProcessTrusted() != 0 }
    }

    /// Open the macOS Accessibility + virtual input backend. Does not emit any
    /// synthetic events during construction.
    pub fn open(start_human_tap: bool) -> Result<Self> {
        if !Self::is_trusted() {
            bail!("macOS Accessibility permission (AXIsProcessTrusted) is not granted");
        }
        let system_wide = unsafe { CfPtr::from_create(AXUIElementCreateSystemWide()) }
            .ok_or_else(|| anyhow!("AXUIElementCreateSystemWide returned null"))?;
        let event_source = unsafe { CfPtr::from_create(CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE)) }
            .ok_or_else(|| anyhow!("CGEventSourceCreate(kCGEventSourceStatePrivate) returned null"))?;
        let tap = if start_human_tap {
            Some(HumanActivityTap::start()?)
        } else {
            None
        };
        let pointer = current_pointer_location().unwrap_or_default();
        let mut backend = Self {
            system_wide,
            event_source,
            tap,
            focus_generation: Arc::new(AtomicU64::new(0)),
            focus_watcher: None,
            held_flags: 0,
            last_focus_id: None,
            last_virtual_pointer: pointer,
        };
        backend.ensure_focus_watcher();
        Ok(backend)
    }

    fn focused_app_pid(&self) -> Option<i32> {
        let app = ax_copy_attr(self.system_wide.as_ptr(), "AXFocusedApplication")?;
        let mut pid: i32 = 0;
        let err = unsafe { AXUIElementGetPid(app.as_ptr(), &mut pid) };
        (err == 0 && pid > 0).then_some(pid)
    }

    fn ensure_focus_watcher(&mut self) {
        let Some(pid) = self.focused_app_pid() else {
            return;
        };
        if self.focus_watcher.as_ref().is_some_and(|w| w.pid() == pid) {
            return;
        }
        self.focus_watcher = AxFocusWatcher::start(pid, Arc::clone(&self.focus_generation)).ok();
    }

    fn focused_app_name(&self) -> Option<String> {
        let app = ax_copy_attr(self.system_wide.as_ptr(), "AXFocusedApplication")?;
        ax_string_attr(app.as_ptr(), "AXTitle")
    }

    fn read_subtree(
        &self,
        el: AXUIElementRef,
        app_name: Option<&str>,
        focused_ref: Option<&CfPtr>,
        remaining_depth: usize,
    ) -> AccessibleNode {
        let is_focused = focused_ref
            .is_some_and(|f| unsafe { CFEqual(f.as_ptr(), el) != 0 });
        let element = read_ax_element(el, app_name, is_focused);
        let mut children = Vec::new();
        if remaining_depth > 0 {
            if let Some(arr) = ax_copy_attr(el, "AXChildren") {
                unsafe {
                    if CFGetTypeID(arr.as_ptr()) == CFArrayGetTypeID() {
                        let count = CFArrayGetCount(arr.as_ptr()).clamp(0, 128);
                        for idx in 0..count {
                            let child = CFArrayGetValueAtIndex(arr.as_ptr(), idx);
                            if !child.is_null() {
                                children.push(self.read_subtree(
                                    child,
                                    app_name,
                                    focused_ref,
                                    remaining_depth - 1,
                                ));
                            }
                        }
                    }
                }
            }
        }
        AccessibleNode { element, children }
    }
}

fn current_pointer_location() -> Option<CGPoint> {
    let ev = unsafe { CGEventCreate(ptr::null()) };
    if ev.is_null() {
        return None;
    }
    let pt = unsafe { CGEventGetLocation(ev) };
    unsafe { CFRelease(ev as CFTypeRef) };
    Some(pt)
}

fn post_tagged_event(ev: CGEventRef, flags: u64) -> Result<()> {
    if ev.is_null() {
        bail!("CGEvent creation returned null");
    }
    unsafe {
        CGEventSetFlags(ev, flags);
        CGEventSetIntegerValueField(ev, K_CG_EVENT_SOURCE_USER_DATA, OUR_VIRTUAL_EVENT_TAG);
        CGEventPost(K_CG_HID_EVENT_TAP, ev);
        CFRelease(ev as CFTypeRef);
    }
    Ok(())
}

impl AssistiveBackend for MacAssistiveBackend {
    fn focused_element(&mut self) -> Result<Option<AccessibleElement>> {
        self.ensure_focus_watcher();
        let app_name = self.focused_app_name();
        let focused = ax_copy_attr(self.system_wide.as_ptr(), "AXFocusedUIElement");
        let element = focused.map(|f| read_ax_element(f.as_ptr(), app_name.as_deref(), true));
        let next_id = element.as_ref().map(|e| e.id.clone());
        if next_id != self.last_focus_id {
            self.last_focus_id = next_id;
            self.focus_generation.fetch_add(1, Ordering::AcqRel);
        }
        Ok(element)
    }

    fn element_at(&mut self, x: f64, y: f64) -> Result<Option<AccessibleElement>> {
        let mut hit: AXUIElementRef = ptr::null();
        let err = unsafe {
            AXUIElementCopyElementAtPosition(
                self.system_wide.as_ptr(),
                x as f32,
                y as f32,
                &mut hit,
            )
        };
        if err != 0 || hit.is_null() {
            return Ok(None);
        }
        let owned = unsafe { CfPtr::from_create(hit) };
        let app_name = self.focused_app_name();
        Ok(owned.map(|el| read_ax_element(el.as_ptr(), app_name.as_deref(), false)))
    }

    fn accessibility_tree(&mut self, max_depth: usize) -> Result<Vec<AccessibleNode>> {
        let Some(app) = ax_copy_attr(self.system_wide.as_ptr(), "AXFocusedApplication") else {
            return Ok(Vec::new());
        };
        let app_name = ax_string_attr(app.as_ptr(), "AXTitle");
        let focused_ref = ax_copy_attr(self.system_wide.as_ptr(), "AXFocusedUIElement");
        let mut roots = Vec::new();
        if let Some(windows) = ax_copy_attr(app.as_ptr(), "AXWindows") {
            unsafe {
                if CFGetTypeID(windows.as_ptr()) == CFArrayGetTypeID() {
                    let count = CFArrayGetCount(windows.as_ptr()).clamp(0, 32);
                    for idx in 0..count {
                        let win = CFArrayGetValueAtIndex(windows.as_ptr(), idx);
                        if !win.is_null() {
                            roots.push(self.read_subtree(
                                win,
                                app_name.as_deref(),
                                focused_ref.as_ref(),
                                max_depth,
                            ));
                        }
                    }
                }
            }
        }
        Ok(roots)
    }

    fn activity_snapshot(&mut self) -> Result<ActivitySnapshot> {
        // Read-only cursor observation: never overwrite `self.last_virtual_pointer`
        // with a stale pre-move cursor position.
        let pointer = current_pointer_location().map(|p| (p.x, p.y));
        Ok(ActivitySnapshot {
            human_input_epoch: self.tap.as_ref().map_or(0, HumanActivityTap::epoch),
            focus_generation: self.focus_generation.load(Ordering::Acquire),
            pointer,
        })
    }

    fn key_down(&mut self, key: VirtualKey) -> Result<()> {
        let mod_flag = mac_modifier_flag(key);
        if mod_flag != 0 {
            self.held_flags |= mod_flag;
        }
        if let Some(code) = mac_virtual_keycode(key) {
            let ev = unsafe { CGEventCreateKeyboardEvent(self.event_source.as_ptr(), code, true) };
            return post_tagged_event(ev, self.held_flags);
        }
        if let VirtualKey::Char(ch) = key {
            let chord_mods = self.held_flags
                & (K_CG_EVENT_FLAG_MASK_COMMAND
                    | K_CG_EVENT_FLAG_MASK_CONTROL
                    | K_CG_EVENT_FLAG_MASK_ALTERNATE);
            if chord_mods != 0 {
                let code = mac_ansi_char_keycode(ch)
                    .ok_or_else(|| anyhow!("no macOS shortcut keycode for {ch:?}"))?;
                let ev = unsafe { CGEventCreateKeyboardEvent(self.event_source.as_ptr(), code, true) };
                return post_tagged_event(ev, self.held_flags);
            }
            let mut utf16 = [0u16; 2];
            let slice = ch.encode_utf16(&mut utf16);
            let ev = unsafe { CGEventCreateKeyboardEvent(self.event_source.as_ptr(), 0, true) };
            if !ev.is_null() {
                unsafe { CGEventKeyboardSetUnicodeString(ev, slice.len(), slice.as_ptr()) };
            }
            return post_tagged_event(ev, self.held_flags);
        }
        Ok(())
    }

    fn key_up(&mut self, key: VirtualKey) -> Result<()> {
        let mod_flag = mac_modifier_flag(key);
        if mod_flag != 0 {
            self.held_flags &= !mod_flag;
        }
        if let Some(code) = mac_virtual_keycode(key) {
            let ev = unsafe { CGEventCreateKeyboardEvent(self.event_source.as_ptr(), code, false) };
            return post_tagged_event(ev, self.held_flags);
        }
        if let VirtualKey::Char(ch) = key {
            let chord_mods = self.held_flags
                & (K_CG_EVENT_FLAG_MASK_COMMAND
                    | K_CG_EVENT_FLAG_MASK_CONTROL
                    | K_CG_EVENT_FLAG_MASK_ALTERNATE);
            if chord_mods != 0 {
                let code = mac_ansi_char_keycode(ch)
                    .ok_or_else(|| anyhow!("no macOS shortcut keycode for {ch:?}"))?;
                let ev = unsafe { CGEventCreateKeyboardEvent(self.event_source.as_ptr(), code, false) };
                return post_tagged_event(ev, self.held_flags);
            }
            let mut utf16 = [0u16; 2];
            let slice = ch.encode_utf16(&mut utf16);
            let ev = unsafe { CGEventCreateKeyboardEvent(self.event_source.as_ptr(), 0, false) };
            if !ev.is_null() {
                unsafe { CGEventKeyboardSetUnicodeString(ev, slice.len(), slice.as_ptr()) };
            }
            return post_tagged_event(ev, self.held_flags);
        }
        Ok(())
    }

    fn type_char(&mut self, ch: char) -> Result<()> {
        self.key_down(VirtualKey::Char(ch))?;
        self.key_up(VirtualKey::Char(ch))
    }

    fn mouse_move(&mut self, x: f64, y: f64) -> Result<()> {
        let pt = CGPoint { x, y };
        self.last_virtual_pointer = pt;
        let ev = unsafe {
            CGEventCreateMouseEvent(
                self.event_source.as_ptr(),
                K_CG_EVENT_MOUSE_MOVED,
                pt,
                K_CG_MOUSE_BUTTON_LEFT,
            )
        };
        post_tagged_event(ev, self.held_flags)
    }

    fn mouse_down(&mut self, button: MouseButton) -> Result<()> {
        let (etype, mbtn) = match button {
            MouseButton::Left => (K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_LEFT),
            MouseButton::Right => (K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_RIGHT),
            MouseButton::Middle => (K_CG_EVENT_OTHER_MOUSE_DOWN, K_CG_MOUSE_BUTTON_CENTER),
        };
        // Emit strictly at `self.last_virtual_pointer` (updated only by `mouse_move`),
        // never a stale observed cursor from `activity_snapshot`.
        let pt = self.last_virtual_pointer;
        let ev = unsafe { CGEventCreateMouseEvent(self.event_source.as_ptr(), etype, pt, mbtn) };
        post_tagged_event(ev, self.held_flags)
    }

    fn mouse_up(&mut self, button: MouseButton) -> Result<()> {
        let (etype, mbtn) = match button {
            MouseButton::Left => (K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT),
            MouseButton::Right => (K_CG_EVENT_RIGHT_MOUSE_UP, K_CG_MOUSE_BUTTON_RIGHT),
            MouseButton::Middle => (K_CG_EVENT_OTHER_MOUSE_UP, K_CG_MOUSE_BUTTON_CENTER),
        };
        let pt = self.last_virtual_pointer;
        let ev = unsafe { CGEventCreateMouseEvent(self.event_source.as_ptr(), etype, pt, mbtn) };
        post_tagged_event(ev, self.held_flags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ax_role_mapping_redacts_secure_text_fields() {
        assert_eq!(
            map_ax_role("AXTextField", Some("AXSecureTextField")),
            ElementRole::PasswordField
        );
        assert_eq!(
            map_ax_role("AXSecureTextField", None),
            ElementRole::PasswordField
        );
        assert_eq!(map_ax_role("AXTextField", None), ElementRole::TextField);
        assert_eq!(map_ax_role("AXButton", None), ElementRole::Button);
    }

    #[test]
    fn mac_keycode_table_maps_standard_modifiers_and_ansi_shortcuts() {
        assert_eq!(mac_virtual_keycode(VirtualKey::Shift), Some(56));
        assert_eq!(mac_virtual_keycode(VirtualKey::Meta), Some(55));
        assert_eq!(mac_virtual_keycode(VirtualKey::Escape), Some(53));
        assert_eq!(mac_virtual_keycode(VirtualKey::Char('ä')), None);
        assert_eq!(mac_ansi_char_keycode('a'), Some(0));
        assert_eq!(mac_ansi_char_keycode('c'), Some(8));
        assert_eq!(mac_ansi_char_keycode('V'), Some(9));
        assert_eq!(mac_ansi_char_keycode('ä'), None);
        assert_eq!(mac_modifier_flag(VirtualKey::Meta), K_CG_EVENT_FLAG_MASK_COMMAND);
    }

    #[test]
    fn cf_string_roundtrip_handles_german_umlauts_without_live_input() {
        let s = "Übersicht Straße €";
        let cf = cf_string(s).expect("CFStringCreateWithBytes");
        assert_eq!(cf_to_string(cf.as_ptr()).as_deref(), Some(s));
    }
}
