//! Linux AT-SPI2 accessibility perception over the existing `zbus` dependency.
//!
//! Connects to the desktop's AT-SPI2 bus via `org.a11y.Bus.GetAddress`, walks
//! the `org.a11y.atspi.Registry` tree, reads focused element identity, editable
//! text, caret/selection range, and screen extents, and strictly skips text
//! queries on `password text` (`ATSPI_ROLE_PASSWORD_TEXT`) elements so
//! plaintext secrets never enter the process.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use erlkonig_core::assistive::{
    AccessibleElement, AccessibleNode, ActivitySnapshot, CaretSelection, ElementId, ElementRole,
    Rect, TextValue,
};
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const A11Y_BUS_NAME: &str = "org.a11y.Bus";
const A11Y_BUS_PATH: &str = "/org/a11y/bus";
const REGISTRY_NAME: &str = "org.a11y.atspi.Registry";
const REGISTRY_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";

const IFACE_ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const IFACE_TEXT: &str = "org.a11y.atspi.Text";
const IFACE_COMPONENT: &str = "org.a11y.atspi.Component";
const IFACE_REGISTRY: &str = "org.a11y.atspi.Registry";
const IFACE_PROPS: &str = "org.freedesktop.DBus.Properties";

// Exact AT-SPI2 StateType enum ordinals (verified against Atspi 2.0 typelib).
const STATE_EDITABLE: u32 = 7;
const STATE_ENABLED: u32 = 8;
const STATE_FOCUSED: u32 = 12;
const STATE_SENSITIVE: u32 = 24;
const STATE_SHOWING: u32 = 25;
const STATE_VISIBLE: u32 = 30;
const COORD_TYPE_SCREEN: u32 = 0;

/// Live AT-SPI2 accessibility bus client backed by blocking `zbus`.
pub struct LinuxAtSpiReader {
    conn: Connection,
}

/// Background listener for AT-SPI2 `object:state-changed:focused` signals that
/// bumps a monotonic `focus_generation` counter so fast `A -> B -> A` bounces
/// are caught even between polling snapshots.
pub struct AtSpiFocusWatcher {
    conn: Option<Connection>,
    generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AtSpiFocusWatcher {
    pub fn start(address: &str) -> Result<Self> {
        let conn = zbus::blocking::connection::Builder::address(address)
            .with_context(|| format!("parse AT-SPI2 bus address {address:?}"))?
            .build()
            .context("connect AT-SPI2 focus watcher")?;

        let _ = conn.call_method(
            Some(REGISTRY_NAME),
            "/org/a11y/atspi/registry",
            Some(IFACE_REGISTRY),
            "RegisterEvent",
            &("object:state-changed:focused",),
        );

        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.a11y.atspi.Event.Object")?
            .member("StateChanged")?
            .build();
        let iter = MessageIterator::for_match_rule(rule, &conn, Some(64))
            .context("subscribe to AT-SPI2 StateChanged signals")?;

        let generation = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let gen_bg = Arc::clone(&generation);
        let stop_bg = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name("erlkonig-atspi-focus".into())
            .spawn(move || {
                for msg in iter {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(msg) = msg else {
                        break;
                    };
                    if let Ok((detail, _d1, _d2, _any, _props)) = msg.body().deserialize::<(
                        String,
                        i32,
                        i32,
                        OwnedValue,
                        std::collections::HashMap<String, OwnedValue>,
                    )>() {
                        if detail == "focused" {
                            gen_bg.fetch_add(1, Ordering::AcqRel);
                        }
                    } else if let Ok((detail, _d1, _d2)) =
                        msg.body().deserialize::<(String, i32, i32)>()
                    {
                        if detail == "focused" {
                            gen_bg.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                }
            })
            .context("spawn AT-SPI2 focus watcher thread")?;

        Ok(Self {
            conn: Some(conn),
            generation,
            stop,
            thread: Some(thread),
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

impl Drop for AtSpiFocusWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Close the underlying D-Bus connection so the blocking MessageIterator
        // wakes immediately and the background watcher thread joins cleanly.
        if let Some(conn) = self.conn.take() {
            let _ = conn.close();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl LinuxAtSpiReader {
    /// Discover the AT-SPI2 bus address from the current session D-Bus and connect.
    pub fn connect_session() -> Result<(Self, String)> {
        let session = Connection::session().context("connect session D-Bus for AT-SPI2")?;
        let reply = session
            .call_method(Some(A11Y_BUS_NAME), A11Y_BUS_PATH, Some(A11Y_BUS_NAME), "GetAddress", &())
            .context("query org.a11y.Bus.GetAddress")?;
        let addr: String = reply
            .body()
            .deserialize()
            .context("decode AT-SPI2 bus address")?;
        if addr.trim().is_empty() {
            return Err(anyhow!("org.a11y.Bus returned an empty address"));
        }
        let reader = Self::connect_address(&addr)?;
        Ok((reader, addr))
    }

    /// Connect directly to a known AT-SPI2 bus address.
    pub fn connect_address(address: &str) -> Result<Self> {
        let conn = zbus::blocking::connection::Builder::address(address)
            .with_context(|| format!("parse AT-SPI2 address {address:?}"))?
            .build()
            .context("connect AT-SPI2 bus")?;
        Ok(Self { conn })
    }

    /// Snapshot the desktop accessibility tree up to `max_depth`.
    pub fn accessibility_tree(&self, max_depth: usize) -> Result<Vec<AccessibleNode>> {
        let root_count = self.child_count(REGISTRY_NAME, REGISTRY_ROOT_PATH)?;
        let mut apps = Vec::new();
        for idx in 0..root_count {
            let Ok((bus, path)) = self.child_at_index(REGISTRY_NAME, REGISTRY_ROOT_PATH, idx) else {
                continue;
            };
            if bus.is_empty() || path.as_str() == "/org/a11y/atspi/null" {
                continue;
            }
            let app_name = self.name(&bus, path.as_str()).unwrap_or_default();
            if let Ok(node) = self.read_subtree(&bus, path.as_str(), Some(&app_name), max_depth) {
                apps.push(node);
            }
        }
        Ok(apps)
    }

    /// Find the currently focused accessible element (`STATE_FOCUSED`), reading
    /// text/extents ONLY once the focused node is found (avoiding desktop-wide
    /// `Text.GetText` dumps on unfocused widgets).
    pub fn focused_element(&self, max_depth: usize) -> Result<Option<AccessibleElement>> {
        let root_count = self.child_count(REGISTRY_NAME, REGISTRY_ROOT_PATH)?;
        for idx in 0..root_count {
            let Ok((bus, path)) = self.child_at_index(REGISTRY_NAME, REGISTRY_ROOT_PATH, idx) else {
                continue;
            };
            if bus.is_empty() || path.as_str() == "/org/a11y/atspi/null" {
                continue;
            }
            let app_name = self.name(&bus, path.as_str()).unwrap_or_default();
            if let Some(el) =
                self.find_focused_lightweight(&bus, path.as_str(), Some(&app_name), max_depth)
            {
                return Ok(Some(el));
            }
        }
        Ok(None)
    }

    fn find_focused_lightweight(
        &self,
        bus: &str,
        path: &str,
        app_name: Option<&str>,
        remaining_depth: usize,
    ) -> Option<AccessibleElement> {
        let states = self.state_set(bus, path).unwrap_or_default();
        if has_state(&states, STATE_FOCUSED) {
            return self.read_element(bus, path, app_name).ok();
        }
        if remaining_depth == 0 {
            return None;
        }
        let count = self.child_count(bus, path).unwrap_or(0).clamp(0, 256);
        for idx in 0..count {
            let Ok((cbus, cpath)) = self.child_at_index(bus, path, idx) else {
                continue;
            };
            if cbus.is_empty() || cpath.as_str() == "/org/a11y/atspi/null" {
                continue;
            }
            if let Some(el) =
                self.find_focused_lightweight(&cbus, cpath.as_str(), app_name, remaining_depth - 1)
            {
                return Some(el);
            }
        }
        None
    }

    /// Read one specific AT-SPI2 accessible element by its `ElementId` (`bus|path`).
    pub fn read_element_by_id(&self, id: &ElementId, app_name: Option<&str>) -> Result<AccessibleElement> {
        let (bus, path) = split_element_id(id)?;
        self.read_element(bus, path, app_name)
    }

    /// Query the deepest currently visible/showing accessible element at screen
    /// point `(x, y)` inside the enumerated top-level applications.
    pub fn element_at(&self, x: f64, y: f64, max_depth: usize) -> Result<Option<AccessibleElement>> {
        let root_count = self.child_count(REGISTRY_NAME, REGISTRY_ROOT_PATH)?;
        for idx in (0..root_count).rev() {
            let Ok((bus, path)) = self.child_at_index(REGISTRY_NAME, REGISTRY_ROOT_PATH, idx) else {
                continue;
            };
            if bus.is_empty() || path.as_str() == "/org/a11y/atspi/null" {
                continue;
            }
            let app_name = self.name(&bus, path.as_str()).unwrap_or_default();
            if let Some(el) =
                self.find_visible_at_point(&bus, path.as_str(), Some(&app_name), x, y, max_depth)
            {
                return Ok(Some(el));
            }
        }
        Ok(None)
    }

    fn find_visible_at_point(
        &self,
        bus: &str,
        path: &str,
        app_name: Option<&str>,
        x: f64,
        y: f64,
        remaining_depth: usize,
    ) -> Option<AccessibleElement> {
        if remaining_depth > 0 {
            let count = self.child_count(bus, path).unwrap_or(0).clamp(0, 256);
            for idx in (0..count).rev() {
                let Ok((cbus, cpath)) = self.child_at_index(bus, path, idx) else {
                    continue;
                };
                if cbus.is_empty() || cpath.as_str() == "/org/a11y/atspi/null" {
                    continue;
                }
                if let Some(hit) = self.find_visible_at_point(
                    &cbus,
                    cpath.as_str(),
                    app_name,
                    x,
                    y,
                    remaining_depth - 1,
                ) {
                    return Some(hit);
                }
            }
        }
        let states = self.state_set(bus, path).unwrap_or_default();
        if !has_state(&states, STATE_SHOWING) || !has_state(&states, STATE_VISIBLE) {
            return None;
        }
        let bounds = self.extents(bus, path).ok().flatten()?;
        if bounds.contains(x, y) {
            self.read_element(bus, path, app_name).ok()
        } else {
            None
        }
    }

    fn read_subtree(
        &self,
        bus: &str,
        path: &str,
        app_name: Option<&str>,
        remaining_depth: usize,
    ) -> Result<AccessibleNode> {
        let element = self.read_element(bus, path, app_name)?;
        let mut children = Vec::new();
        if remaining_depth > 0 {
            let count = self.child_count(bus, path).unwrap_or(0).clamp(0, 256);
            for idx in 0..count {
                let Ok((cbus, cpath)) = self.child_at_index(bus, path, idx) else {
                    continue;
                };
                if cbus.is_empty() || cpath.as_str() == "/org/a11y/atspi/null" {
                    continue;
                }
                if let Ok(child) =
                    self.read_subtree(&cbus, cpath.as_str(), app_name, remaining_depth - 1)
                {
                    children.push(child);
                }
            }
        }
        Ok(AccessibleNode { element, children })
    }

    fn read_element(
        &self,
        bus: &str,
        path: &str,
        app_name: Option<&str>,
    ) -> Result<AccessibleElement> {
        let name = self.name(bus, path).unwrap_or_default();
        let role_name = self.role_name(bus, path).unwrap_or_default();
        let role = map_atspi_role(&role_name);
        let states = self.state_set(bus, path).unwrap_or_default();
        let focused = has_state(&states, STATE_FOCUSED);
        let editable = has_state(&states, STATE_EDITABLE);
        let enabled = has_state(&states, STATE_ENABLED) && has_state(&states, STATE_SENSITIVE);
        let bounds = self.extents(bus, path).ok().flatten();

        // Never invoke Text.GetText on password fields so secret bytes never
        // cross D-Bus or enter this process's memory.
        let (caret, value) = if role == ElementRole::PasswordField {
            (None, TextValue::Redacted)
        } else {
            self.read_text_iface(bus, path)
        };

        Ok(AccessibleElement::new(
            make_element_id(bus, path),
            role,
            name,
            app_name.map(str::to_owned),
            bounds,
            focused,
            editable,
            enabled,
            caret,
            value,
        ))
    }

    fn get_prop(&self, bus: &str, path: &str, iface: &str, prop: &str) -> Result<OwnedValue> {
        let reply = self.conn.call_method(
            Some(bus),
            path,
            Some(IFACE_PROPS),
            "Get",
            &(iface, prop),
        )?;
        let val: OwnedValue = reply.body().deserialize()?;
        Ok(val)
    }

    fn name(&self, bus: &str, path: &str) -> Result<String> {
        let v = self.get_prop(bus, path, IFACE_ACCESSIBLE, "Name")?;
        Ok(match Value::from(v) {
            Value::Str(s) => s.to_string(),
            _ => String::new(),
        })
    }

    fn child_count(&self, bus: &str, path: &str) -> Result<i32> {
        let v = self.get_prop(bus, path, IFACE_ACCESSIBLE, "ChildCount")?;
        Ok(match Value::from(v) {
            Value::I32(n) => n,
            Value::U32(n) => n as i32,
            _ => 0,
        })
    }

    fn child_at_index(&self, bus: &str, path: &str, index: i32) -> Result<(String, OwnedObjectPath)> {
        let reply = self.conn.call_method(
            Some(bus),
            path,
            Some(IFACE_ACCESSIBLE),
            "GetChildAtIndex",
            &(index,),
        )?;
        let child: (String, OwnedObjectPath) = reply.body().deserialize()?;
        Ok(child)
    }

    fn role_name(&self, bus: &str, path: &str) -> Result<String> {
        let reply = self.conn.call_method(
            Some(bus),
            path,
            Some(IFACE_ACCESSIBLE),
            "GetRoleName",
            &(),
        )?;
        Ok(reply.body().deserialize()?)
    }

    fn state_set(&self, bus: &str, path: &str) -> Result<Vec<u32>> {
        let reply = self.conn.call_method(
            Some(bus),
            path,
            Some(IFACE_ACCESSIBLE),
            "GetState",
            &(),
        )?;
        Ok(reply.body().deserialize()?)
    }

    fn extents(&self, bus: &str, path: &str) -> Result<Option<Rect>> {
        let reply = self.conn.call_method(
            Some(bus),
            path,
            Some(IFACE_COMPONENT),
            "GetExtents",
            &(COORD_TYPE_SCREEN,),
        )?;
        let (x, y, w, h): (i32, i32, i32, i32) = reply.body().deserialize()?;
        let rect = Rect {
            x: x as f64,
            y: y as f64,
            width: w as f64,
            height: h as f64,
        };
        Ok(rect.is_valid().then_some(rect))
    }

    fn read_text_iface(&self, bus: &str, path: &str) -> (Option<CaretSelection>, TextValue) {
        let Ok(cnt_val) = self.get_prop(bus, path, IFACE_TEXT, "CharacterCount") else {
            return (None, TextValue::Absent);
        };
        let char_count = match Value::from(cnt_val) {
            Value::I32(n) => n.max(0),
            Value::U32(n) => n as i32,
            _ => return (None, TextValue::Absent),
        };
        let caret = self
            .get_prop(bus, path, IFACE_TEXT, "CaretOffset")
            .ok()
            .and_then(|v| match Value::from(v) {
                Value::I32(n) if n >= 0 => Some(CaretSelection {
                    caret: n as usize,
                    anchor: None,
                }),
                _ => None,
            });
        let text = if char_count == 0 {
            TextValue::Plain(String::new())
        } else {
            match self.conn.call_method(
                Some(bus),
                path,
                Some(IFACE_TEXT),
                "GetText",
                &(0i32, char_count),
            ) {
                Ok(reply) => match reply.body().deserialize::<String>() {
                    Ok(s) => TextValue::Plain(s),
                    Err(_) => TextValue::Absent,
                },
                Err(_) => TextValue::Absent,
            }
        };
        (caret, text)
    }
}

pub fn make_element_id(bus: &str, path: &str) -> ElementId {
    ElementId(format!("{bus}|{path}"))
}

pub fn split_element_id(id: &ElementId) -> Result<(&str, &str)> {
    id.as_str()
        .split_once('|')
        .ok_or_else(|| anyhow!("malformed AT-SPI2 ElementId {:?}", id.as_str()))
}

pub fn has_state(words: &[u32], state_ordinal: u32) -> bool {
    let word = (state_ordinal / 32) as usize;
    let bit = state_ordinal % 32;
    words
        .get(word)
        .is_some_and(|w| (*w & (1u32 << bit)) != 0)
}

pub fn map_atspi_role(role_name: &str) -> ElementRole {
    match role_name {
        "frame" | "window" | "dialog" => ElementRole::Window,
        "password text" => ElementRole::PasswordField,
        "text" | "entry" => ElementRole::TextField,
        "document text" | "document web" => ElementRole::TextArea,
        "push button" | "toggle button" => ElementRole::Button,
        "check box" => ElementRole::CheckBox,
        "combo box" => ElementRole::ComboBox,
        "link" => ElementRole::Link,
        "menu item" | "check menu item" | "radio menu item" => ElementRole::MenuItem,
        "label" => ElementRole::Label,
        "panel" | "filler" | "application" | "scroll pane" | "page tab" => ElementRole::Container,
        other => ElementRole::Other(other.to_owned()),
    }
}

fn find_focused<'a>(nodes: &'a [AccessibleNode]) -> Option<&'a AccessibleElement> {
    for node in nodes {
        if node.element.focused {
            return Some(&node.element);
        }
        if let Some(found) = find_focused(&node.children) {
            return Some(found);
        }
    }
    None
}

fn deepest_element_containing<'a>(
    nodes: &'a [AccessibleNode],
    x: f64,
    y: f64,
) -> Option<&'a AccessibleElement> {
    for node in nodes.iter().rev() {
        if let Some(child_hit) = deepest_element_containing(&node.children, x, y) {
            return Some(child_hit);
        }
        if node.element.bounds.is_some_and(|b| b.contains(x, y)) {
            return Some(&node.element);
        }
    }
    None
}

pub fn default_activity_snapshot(watcher: Option<&AtSpiFocusWatcher>) -> ActivitySnapshot {
    ActivitySnapshot {
        human_input_epoch: 0,
        focus_generation: watcher.map_or(0, AtSpiFocusWatcher::generation),
        pointer: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use erlkonig_core::assistive::{
        AssistiveBackend, AssistiveDesk, DeskConfig, MouseButton, TypeOutcome, VirtualKey,
        YieldReason,
    };
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    #[test]
    fn atspi_state_bitmask_matches_verified_ordinals() {
        let mut words = [0u32; 2];
        words[0] |= 1u32 << STATE_EDITABLE;
        words[0] |= 1u32 << STATE_FOCUSED;
        assert!(has_state(&words, STATE_EDITABLE));
        assert!(has_state(&words, STATE_FOCUSED));
        assert!(!has_state(&words, 11)); // FOCUSABLE != FOCUSED
        assert!(!has_state(&words, STATE_ENABLED));
    }

    #[test]
    fn atspi_role_mapping_marks_password_text_as_password_field() {
        assert_eq!(map_atspi_role("password text"), ElementRole::PasswordField);
        assert_eq!(map_atspi_role("text"), ElementRole::TextField);
        assert_eq!(map_atspi_role("push button"), ElementRole::Button);
    }

    struct LiveGtkForm {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        atspi_addr: String,
    }

    impl LiveGtkForm {
        fn spawn() -> Option<Self> {
            if Command::new("which")
                .args(["dbus-run-session", "broadwayd", "python3"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .ok()
                .is_none_or(|s| !s.success())
            {
                return None;
            }
            let py_script = r#"
import os, sys, subprocess, time

disp_num = 60 + (os.getpid() % 30)
broadway = subprocess.Popen(
    ["broadwayd", f":{disp_num}"],
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
time.sleep(0.35)
os.environ["GDK_BACKEND"] = "broadway"
os.environ["BROADWAY_DISPLAY"] = f":{disp_num}"
os.environ["GTK_MODULES"] = "gail:atk-bridge"
os.environ["NO_AT_BRIDGE"] = "0"

import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gtk, Gdk, GLib

import dbus
bus = dbus.SessionBus()
a11y = bus.get_object("org.a11y.Bus", "/org/a11y/bus")
atspi_addr = str(dbus.Interface(a11y, "org.a11y.Bus").GetAddress())

win = Gtk.Window(title="SharedDeskLiveTest")
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
e1 = Gtk.Entry(); e1.get_accessible().set_name("Field A"); e1.set_text("hello ")
e2 = Gtk.Entry(); e2.get_accessible().set_name("Field B")
pw = Gtk.Entry(); pw.set_visibility(False); pw.get_accessible().set_name("Secret Password"); pw.set_text("hunter2")
box.pack_start(e1, False, False, 0)
box.pack_start(e2, False, False, 0)
box.pack_start(pw, False, False, 0)
win.add(box)
win.show_all()

entries = {"A": e1, "B": e2, "PW": pw}

def send_window_focus_in():
    ev = Gdk.Event.new(Gdk.EventType.FOCUS_CHANGE)
    ev.window = win.get_window()
    ev.in_ = True
    ev.send_event = True
    win.event(ev)

def pump_gtk():
    while Gtk.events_pending():
        Gtk.main_iteration_do(False)

def on_stdin(_src, _cond):
    line = sys.stdin.readline()
    if not line:
        Gtk.main_quit()
        return False
    cmd = line.rstrip("\n")
    if cmd == "QUIT":
        Gtk.main_quit()
        return False
    elif cmd.startswith("TYPE "):
        ch = cmd[5:]
        w = win.get_focus()
        if isinstance(w, Gtk.Entry):
            pos = w.get_position()
            w.insert_text(ch, pos)
            w.set_position(pos + len(ch))
        pump_gtk()
        print("OK", flush=True)
    elif cmd.startswith("FOCUS "):
        key = cmd[6:].strip()
        entries[key].grab_focus()
        pump_gtk()
        print("OK", flush=True)
    elif cmd.startswith("CARET "):
        pos = int(cmd[6:].strip())
        w = win.get_focus()
        if isinstance(w, Gtk.Entry):
            w.set_position(pos)
        pump_gtk()
        print("OK", flush=True)
    elif cmd.startswith("RESET_A "):
        txt = cmd[8:]
        e1.set_text(txt)
        e2.set_text("")
        e1.grab_focus()
        e1.set_position(len(txt))
        pump_gtk()
        print("OK", flush=True)
    return True

def ready():
    send_window_focus_in()
    e1.grab_focus()
    e1.set_position(6)
    pump_gtk()
    print(f"READY {atspi_addr}", flush=True)
    GLib.io_add_watch(sys.stdin, GLib.IO_IN | GLib.IO_HUP, on_stdin)
    return False

GLib.timeout_add(450, ready)
try:
    Gtk.main()
finally:
    broadway.terminate()
    broadway.wait(timeout=3)
"#;
            let mut child = Command::new("dbus-run-session")
                .args(["--", "python3", "-u", "-c", py_script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let stdin = child.stdin.take()?;
            let mut stdout = BufReader::new(child.stdout.take()?);
            let mut line = String::new();
            loop {
                line.clear();
                let n = stdout.read_line(&mut line).ok()?;
                if n == 0 {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                if let Some(addr) = line.trim().strip_prefix("READY ") {
                    return Some(Self {
                        child,
                        stdin,
                        stdout,
                        atspi_addr: addr.to_owned(),
                    });
                }
            }
        }

        fn send_cmd(&mut self, cmd: &str) -> Result<String> {
            writeln!(self.stdin, "{cmd}")?;
            self.stdin.flush()?;
            let mut line = String::new();
            self.stdout.read_line(&mut line)?;
            Ok(line.trim().to_owned())
        }
    }

    impl Drop for LiveGtkForm {
        fn drop(&mut self) {
            let _ = writeln!(self.stdin, "QUIT");
            let _ = self.stdin.flush();
            let _ = self.child.wait();
        }
    }

    /// 100% pure AT-SPI2 perception backend: reads `focused_element()` directly
    /// from GTK3's real AT-SPI2 `STATE_FOCUSED` bit and reads `focus_generation`
    /// directly from `AtSpiFocusWatcher`'s live D-Bus `StateChanged("focused")`
    /// signal subscription. Virtual characters dispatch into `win.get_focus()`.
    struct LiveAtSpiGtkBackend {
        form: LiveGtkForm,
        reader: LinuxAtSpiReader,
        watcher: AtSpiFocusWatcher,
        sleep_count: usize,
        intervention: Option<(usize, Box<dyn FnMut(&mut LiveGtkForm, &AtSpiFocusWatcher)>)>,
    }

    impl LiveAtSpiGtkBackend {
        fn find_by_name(nodes: &[AccessibleNode], target: &str) -> Option<AccessibleElement> {
            for n in nodes {
                if n.element.name == target {
                    return Some(n.element.clone());
                }
                if let Some(hit) = Self::find_by_name(&n.children, target) {
                    return Some(hit);
                }
            }
            None
        }

        fn wait_for_watcher_advance(watcher: &AtSpiFocusWatcher, prev: u64) {
            let start = std::time::Instant::now();
            while watcher.generation() == prev && start.elapsed() < Duration::from_millis(500) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl AssistiveBackend for LiveAtSpiGtkBackend {
        fn focused_element(&mut self) -> Result<Option<AccessibleElement>> {
            self.reader.focused_element(10)
        }

        fn element_at(&mut self, x: f64, y: f64) -> Result<Option<AccessibleElement>> {
            self.reader.element_at(x, y, 10)
        }

        fn accessibility_tree(&mut self, max_depth: usize) -> Result<Vec<AccessibleNode>> {
            self.reader.accessibility_tree(max_depth)
        }

        fn activity_snapshot(&mut self) -> Result<ActivitySnapshot> {
            Ok(default_activity_snapshot(Some(&self.watcher)))
        }

        fn key_down(&mut self, _key: VirtualKey) -> Result<()> {
            Ok(())
        }

        fn key_up(&mut self, _key: VirtualKey) -> Result<()> {
            Ok(())
        }

        fn type_char(&mut self, ch: char) -> Result<()> {
            let reply = self.form.send_cmd(&format!("TYPE {ch}"))?;
            assert_eq!(reply, "OK");
            Ok(())
        }

        fn mouse_move(&mut self, _x: f64, _y: f64) -> Result<()> {
            Ok(())
        }

        fn mouse_down(&mut self, _button: MouseButton) -> Result<()> {
            Ok(())
        }

        fn mouse_up(&mut self, _button: MouseButton) -> Result<()> {
            Ok(())
        }

        fn sleep(&mut self, _duration: Duration) {
            self.sleep_count += 1;
            let take = self
                .intervention
                .as_ref()
                .is_some_and(|(at, _)| *at == self.sleep_count);
            if take {
                if let Some((_, mut hook)) = self.intervention.take() {
                    hook(&mut self.form, &self.watcher);
                }
            }
        }
    }

    #[test]
    fn live_gtk3_atspi_reads_tree_redacts_password_and_honors_handover_controls() {
        let Some(form) = LiveGtkForm::spawn() else {
            eprintln!("skipping live AT-SPI2 test: dbus-run-session/broadwayd/GTK3 unavailable");
            return;
        };
        let reader = LinuxAtSpiReader::connect_address(&form.atspi_addr)
            .expect("connect LinuxAtSpiReader to isolated AT-SPI2 bus");
        let watcher = AtSpiFocusWatcher::start(&form.atspi_addr)
            .expect("start live AtSpiFocusWatcher on isolated AT-SPI2 bus");
        let tree = reader.accessibility_tree(10).expect("walk real GTK3 AT-SPI2 tree");

        let field_a = LiveAtSpiGtkBackend::find_by_name(&tree, "Field A")
            .expect("Field A visible over real AT-SPI2");
        let field_b = LiveAtSpiGtkBackend::find_by_name(&tree, "Field B")
            .expect("Field B visible over real AT-SPI2");
        let secret_pw = LiveAtSpiGtkBackend::find_by_name(&tree, "Secret Password")
            .expect("Secret Password visible over real AT-SPI2");

        assert_eq!(field_a.role, ElementRole::TextField);
        assert!(field_a.focused, "Field A must report real AT-SPI2 STATE_FOCUSED");
        assert!(field_a.editable);
        assert_eq!(field_a.value(), &TextValue::Plain("hello ".into()));
        assert_eq!(field_a.caret, Some(CaretSelection { caret: 6, anchor: None }));

        assert_eq!(field_b.role, ElementRole::TextField);
        assert!(!field_b.focused);
        assert_eq!(field_b.value(), &TextValue::Plain(String::new()));

        assert_eq!(secret_pw.role, ElementRole::PasswordField);
        assert_eq!(
            secret_pw.value(),
            &TextValue::Redacted,
            "AT-SPI2 reader must never expose password field text"
        );

        let backend = LiveAtSpiGtkBackend {
            form,
            reader,
            watcher,
            sleep_count: 0,
            intervention: Some((
                6,
                Box::new(|f, w| {
                    let before = w.generation();
                    assert_eq!(f.send_cmd("FOCUS B").unwrap(), "OK");
                    LiveAtSpiGtkBackend::wait_for_watcher_advance(w, before);
                }),
            )),
        };

        let mut desk = AssistiveDesk::new(
            backend,
            DeskConfig {
                inter_key_delay: Duration::from_millis(1),
                ..DeskConfig::default()
            },
        );
        let cancel = AtomicBool::new(false);

        // 1. Mid-word focus handover LIVE over real GTK3 + AT-SPI2: focus moves A -> B.
        let out1 = desk.type_at_caret("CooperativeInput", None, &cancel).unwrap();
        match out1 {
            TypeOutcome::Yielded {
                typed,
                remaining,
                current_focus,
                ..
            } => {
                assert_eq!(typed, "Cooper");
                assert_eq!(remaining, "ativeInput");
                assert_eq!(
                    current_focus.as_ref().map(|e| e.name.as_str()),
                    Some("Field B")
                );
            }
            other => panic!("expected Yielded on A->B focus steal, got {other:?}"),
        }
        let a_after1 = desk
            .backend()
            .reader
            .read_element_by_id(&field_a.id, None)
            .unwrap();
        let b_after1 = desk
            .backend()
            .reader
            .read_element_by_id(&field_b.id, None)
            .unwrap();
        assert_eq!(a_after1.value(), &TextValue::Plain("hello Cooper".into()));
        assert_eq!(b_after1.value(), &TextValue::Plain(String::new()));
        assert!(b_after1.focused, "focus must remain untouched on Field B");

        // 2. Round-trip focus control LIVE: A -> B -> A after char 1,
        //    zero pointer displacement -> real AtSpiFocusWatcher catches the
        //    D-Bus focus transition, pauses typing, and a fresh call succeeds!
        let before_reset = desk.backend().watcher.generation();
        assert_eq!(desk.backend_mut().form.send_cmd("RESET_A hi ").unwrap(), "OK");
        LiveAtSpiGtkBackend::wait_for_watcher_advance(&desk.backend().watcher, before_reset);
        std::thread::sleep(Duration::from_millis(30));

        desk.backend_mut().sleep_count = 0;
        desk.backend_mut().intervention = Some((
            1,
            Box::new(|f, w| {
                let g0 = w.generation();
                assert_eq!(f.send_cmd("FOCUS B").unwrap(), "OK");
                LiveAtSpiGtkBackend::wait_for_watcher_advance(w, g0);
                let g1 = w.generation();
                assert_eq!(f.send_cmd("FOCUS A").unwrap(), "OK");
                LiveAtSpiGtkBackend::wait_for_watcher_advance(w, g1);
            }),
        ));
        let out2 = desk.type_at_caret("Abcdef", None, &cancel).unwrap();
        match out2 {
            TypeOutcome::Yielded {
                reason: YieldReason::FocusTransitionObserved { .. },
                typed,
                remaining,
                current_focus,
                ..
            } => {
                assert_eq!(typed, "A");
                assert_eq!(remaining, "bcdef");
                assert_eq!(
                    current_focus.as_ref().map(|e| e.name.as_str()),
                    Some("Field A")
                );
            }
            other => panic!("expected FocusTransitionObserved on live A->B->A, got {other:?}"),
        }
        let a_after2 = desk
            .backend()
            .reader
            .read_element_by_id(&field_a.id, None)
            .unwrap();
        let b_after2 = desk
            .backend()
            .reader
            .read_element_by_id(&field_b.id, None)
            .unwrap();
        assert_eq!(a_after2.value(), &TextValue::Plain("hi A".into()));
        assert_eq!(b_after2.value(), &TextValue::Plain(String::new()));

        let resumed = desk.type_at_caret("bcdef", None, &cancel).unwrap();
        assert!(matches!(resumed, TypeOutcome::Completed { .. }));
        let a_resumed = desk
            .backend()
            .reader
            .read_element_by_id(&field_a.id, None)
            .unwrap();
        assert_eq!(a_resumed.value(), &TextValue::Plain("hi Abcdef".into()));

        // 3. Caret-move control LIVE: moving caret inside Field A alone yields.
        desk.backend_mut().sleep_count = 0;
        desk.backend_mut().intervention = Some((
            2,
            Box::new(|f, _w| {
                assert_eq!(f.send_cmd("CARET 1").unwrap(), "OK");
            }),
        ));
        let out3 = desk.type_at_caret("12345", None, &cancel).unwrap();
        match out3 {
            TypeOutcome::Yielded {
                reason: YieldReason::CaretMoved { expected, observed },
                typed,
                remaining,
                ..
            } => {
                assert_eq!(expected, CaretSelection { caret: 11, anchor: None });
                assert_eq!(observed, Some(CaretSelection { caret: 1, anchor: None }));
                assert_eq!(typed, "12");
                assert_eq!(remaining, "345");
            }
            other => panic!("expected CaretMoved on live AT-SPI2 caret jump, got {other:?}"),
        }
        let a_after3 = desk
            .backend()
            .reader
            .read_element_by_id(&field_a.id, None)
            .unwrap();
        assert_eq!(a_after3.value(), &TextValue::Plain("hi Abcdef12".into()));
    }
}
