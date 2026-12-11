//! Platform-neutral egui/Lissajous local Secrets entry window.
//!
//! Replaces platform-specific modal alerts with one shared Lissajous card
//! running on the existing main-thread `winit` event loop on both macOS and
//! Linux. Secret values stay in `Zeroizing<String>` buffers inside this UI
//! state and cross only through `SecretPrompt::answer`, never through MCP.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use GORBIE::themes::{
    GorbieButtonStyle, blend, button_light_on, industrial_dark, industrial_fonts, industrial_light,
};
use GORBIE::widgets::{Button, TextField, row_label};
use egui::{
    Align, Align2, Area, CornerRadius, Key, Layout, Margin, Order, RichText, ScrollArea, Sense,
    Stroke, Ui, ViewportId, pos2, vec2,
};
use egui_wgpu::{RendererOptions, WgpuConfiguration, WgpuSetup, winit::Painter};
use erlkonig_core::protected_access::{ProtectedPrompt, Purpose};
use erlkonig_core::secret_entry::{
    AddedEntryField, EntryAnswer, EntryKind, EntryRequest, EntryValue, FieldKind, Id,
    ProvidedEntryField, SecretPrompt, Zeroizing,
};
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowId};

const WINDOW_WIDTH: f32 = 640.0;
const WINDOW_MIN_WIDTH: f32 = 500.0;
const WINDOW_MIN_HEIGHT: f32 = 248.0;
const WINDOW_MAX_INITIAL_HEIGHT: f32 = 560.0;
const UNLOCK_WIDTH: f32 = 540.0;
const UNLOCK_HEIGHT: f32 = 264.0;
const UNLOCK_MIN_WIDTH: f32 = 460.0;
const UNLOCK_MIN_HEIGHT: f32 = 236.0;
const PANEL_MARGIN_X: i8 = 20;
const TOGGLE_MODULES: u32 = 6;
const REMOVE_MODULES: u32 = 3;
const ACTION_MODULES: u32 = 8;
const ADD_FIELD_MENU_ID: &str = "secret_entry_add_field_menu";
const ADDED_FIELD_KINDS: &[(FieldKind, &str)] = &[
    (FieldKind::CustomSecret, "Secret"),
    (FieldKind::CustomText, "Text"),
    (FieldKind::Url, "URL"),
    (FieldKind::Username, "Username"),
    (FieldKind::Password, "Password"),
    (FieldKind::Notes, "Notes"),
];

fn bounded_line(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(*c, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(max_chars)
        .collect()
}

fn hex_prefix_6(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(12);
    for b in bytes.iter().take(6) {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn purpose_summary(purpose: &Purpose) -> String {
    match purpose {
        Purpose::Get => "Reveal raw plaintext".to_owned(),
        Purpose::OpenFacts => "Reveal private item facts".to_owned(),
        Purpose::Inspect => "Inspect private metadata".to_owned(),
        Purpose::ExportText { child } => format!("Export text field {}…", hex_prefix_6(child)),
        Purpose::ExportBytes { child } => format!("Export binary field {}…", hex_prefix_6(child)),
        Purpose::Totp { child } => format!("Generate TOTP code ({}…)", hex_prefix_6(child)),
    }
}

fn field_hint(kind: FieldKind) -> &'static str {
    match kind {
        FieldKind::CustomSecret => "Paste or enter secret",
        FieldKind::CustomText => "Enter value",
        FieldKind::Url => "https://…",
        FieldKind::Username => "Username or email",
        FieldKind::Password => "Password",
        FieldKind::Notes => "Optional note",
    }
}

struct PrimaryRow {
    field_id: Option<Id>,
    label: String,
    hint: String,
    kind: Option<FieldKind>,
    required: bool,
    concealed: bool,
    value: Zeroizing<String>,
    revealed: bool,
}

struct AddedRow {
    id: u64,
    name: String,
    kind: FieldKind,
    value: Zeroizing<String>,
    revealed: bool,
}

/// Pure Lissajous/egui state for one local secret entry prompt.
///
/// Deliberately neither `Debug` nor `Clone`; all entered secret values live in
/// `Zeroizing<String>` buffers that clear on submit, cancel, or drop.
pub struct SecretFormState {
    kind: EntryKind,
    protected: bool,
    title: String,
    subtitle: String,
    workspace_label: String,
    primary: Vec<PrimaryRow>,
    added: Vec<AddedRow>,
    next_added_id: u64,
    focus_added_id: Option<u64>,
    add_field_menu_open: bool,
    protection: Zeroizing<String>,
    protection_confirm: Zeroizing<String>,
    protection_revealed: bool,
    error: Option<String>,
    focus_first: bool,
}

impl SecretFormState {
    pub fn new(request: &EntryRequest) -> Self {
        let workspace_label = bounded_line(&request.workspace_label, 80);
        let (title, subtitle, primary) = match request.kind {
            EntryKind::Login => (
                "Save login".to_owned(),
                format!(
                    "{} · {}",
                    bounded_line(&request.service, 80),
                    bounded_line(&request.name, 80)
                ),
                vec![
                    PrimaryRow {
                        field_id: None,
                        label: "Username".to_owned(),
                        hint: "Username or email".to_owned(),
                        kind: Some(FieldKind::Username),
                        required: true,
                        concealed: false,
                        value: Zeroizing::new(String::new()),
                        revealed: false,
                    },
                    PrimaryRow {
                        field_id: None,
                        label: "Password".to_owned(),
                        hint: "Password".to_owned(),
                        kind: Some(FieldKind::Password),
                        required: true,
                        concealed: true,
                        value: Zeroizing::new(String::new()),
                        revealed: false,
                    },
                ],
            ),
            EntryKind::Secret => (
                "Save secret".to_owned(),
                format!(
                    "{} · {}",
                    bounded_line(&request.service, 80),
                    bounded_line(&request.name, 80)
                ),
                vec![PrimaryRow {
                    field_id: None,
                    label: "Secret value".to_owned(),
                    hint: "Paste or enter secret".to_owned(),
                    kind: Some(FieldKind::CustomSecret),
                    required: true,
                    concealed: true,
                    value: Zeroizing::new(String::new()),
                    revealed: false,
                }],
            ),
            EntryKind::Request => {
                let title = bounded_line(&request.name, 100);
                let subtitle = request
                    .reason
                    .as_deref()
                    .map(|r| bounded_line(r, 160))
                    .unwrap_or_default();
                let primary = request
                    .request_fields
                    .iter()
                    .map(|field| {
                        let hint = field.kind.map(field_hint).unwrap_or("Unsupported role");
                        PrimaryRow {
                            field_id: Some(field.id),
                            label: bounded_line(&field.name, 80),
                            hint: hint.to_owned(),
                            kind: field.kind,
                            required: field.required,
                            concealed: field.concealed,
                            value: Zeroizing::new(String::new()),
                            revealed: false,
                        }
                    })
                    .collect();
                (title, subtitle, primary)
            }
        };

        Self {
            kind: request.kind,
            protected: request.protected,
            title,
            subtitle,
            workspace_label,
            primary,
            added: Vec::new(),
            next_added_id: 1,
            focus_added_id: None,
            add_field_menu_open: false,
            protection: Zeroizing::new(String::new()),
            protection_confirm: Zeroizing::new(String::new()),
            protection_revealed: false,
            error: None,
            focus_first: true,
        }
    }

    pub fn add_custom_field(&mut self, kind: FieldKind) {
        let id = self.next_added_id;
        self.next_added_id += 1;
        self.added.push(AddedRow {
            id,
            name: String::new(),
            kind,
            value: Zeroizing::new(String::new()),
            revealed: false,
        });
        self.focus_added_id = Some(id);
        self.error = None;
    }

    pub fn preferred_height(&self) -> f32 {
        let header_h = if self.subtitle.is_empty() { 76.0 } else { 108.0 };
        let body_margins_h = 28.0;
        let row_gap = 12.0;
        let mut rows_h = 0.0_f32;
        for (i, row) in self.primary.iter().enumerate() {
            if i > 0 {
                rows_h += row_gap;
            }
            rows_h += if row.kind == Some(FieldKind::Notes) { 76.0 } else { 36.0 };
        }
        if !self.added.is_empty() {
            rows_h += 25.0; // divider + spacing
            for (i, row) in self.added.iter().enumerate() {
                if i > 0 {
                    rows_h += row_gap;
                }
                rows_h += if row.kind == FieldKind::Notes { 76.0 } else { 36.0 };
            }
        }
        if self.protected {
            rows_h += 144.0; // divider + section label + 2 passphrase rows
        }
        let footer_h = if self.error.is_some() { 104.0 } else { 76.0 };
        (header_h + body_margins_h + rows_h + footer_h)
            .clamp(WINDOW_MIN_HEIGHT, WINDOW_MAX_INITIAL_HEIGHT)
    }

    /// Render the form into `ctx`. Returns `Some(answer)` when the person
    /// clicks Save (with valid input), Decline, or Cancel / Escape.
    pub fn show(&mut self, ctx: &egui::Context) -> Option<EntryAnswer> {
        let mut outcome = None;
        let add_menu_id = egui::Id::new(ADD_FIELD_MENU_ID);
        let escape_pressed = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        let cmd_enter = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::Enter));

        if escape_pressed {
            if self.add_field_menu_open {
                self.add_field_menu_open = false;
            } else {
                return Some(EntryAnswer::Cancelled);
            }
        }

        let panel_fill = ctx.global_style().visuals.panel_fill;
        let hairline = ctx.global_style().visuals.widgets.noninteractive.bg_stroke.color;
        let text_color = ctx.global_style().visuals.text_color();
        let muted = blend(text_color, panel_fill, 0.45);

        let mut want_save = cmd_enter;
        let footer_frame = egui::Frame::side_top_panel(&ctx.global_style())
            .fill(panel_fill)
            .stroke(Stroke::NONE)
            .inner_margin(Margin {
                left: PANEL_MARGIN_X,
                right: PANEL_MARGIN_X,
                top: 0,
                bottom: 18,
            });
        egui::TopBottomPanel::bottom("secret_entry_footer")
            .frame(footer_frame)
            .min_height(68.0)
            .show_separator_line(false)
            .show(ctx, |ui| {
                paint_divider(ui, hairline);
                if let Some(error) = &self.error {
                    ui.label(RichText::new(error).color(button_light_on()));
                }
                ui.horizontal(|ui| {
                    let add_label = if self.add_field_menu_open {
                        "+ Add field ▴"
                    } else {
                        "+ Add field ▾"
                    };
                    let add_resp = ui.add(
                        Button::new(add_label).selected(self.add_field_menu_open),
                    );
                    let toggled_this_frame = add_resp.clicked();
                    if toggled_this_frame {
                        self.add_field_menu_open = !self.add_field_menu_open;
                    }
                    if self.add_field_menu_open {
                        let gstyle = GorbieButtonStyle::from(ui.style().as_ref());
                        let menu_width = add_resp.rect.width().max(152.0);
                        let mut chosen_kind = None;
                        let area_resp = Area::new(add_menu_id)
                            .fade_in(false)
                            .order(Order::Foreground)
                            .pivot(Align2::LEFT_BOTTOM)
                            .fixed_pos(pos2(add_resp.rect.left(), add_resp.rect.top() - 4.0))
                            .show(ctx, |ui| {
                                let pad = 4.0_f32;
                                let row_h = 28.0_f32;
                                let gap = 2.0_f32;
                                let n = ADDED_FIELD_KINDS.len() as f32;
                                let body_h =
                                    pad * 2.0 + n * row_h + (n - 1.0).max(0.0) * gap;
                                let body_w = menu_width + pad * 2.0;
                                let (body_rect, _) = ui.allocate_exact_size(
                                    vec2(body_w, body_h),
                                    Sense::hover(),
                                );
                                // Paint crisp opaque floating-paper drop-block shadow + face,
                                // matching GORBIE::widgets::Button exactly.
                                let shadow_rect = body_rect.translate(gstyle.shadow_offset);
                                ui.painter().rect_filled(
                                    shadow_rect,
                                    CornerRadius::ZERO,
                                    gstyle.shadow,
                                );
                                ui.painter().rect_filled(
                                    body_rect,
                                    CornerRadius::ZERO,
                                    gstyle.fill,
                                );
                                ui.painter().rect_stroke(
                                    body_rect,
                                    CornerRadius::ZERO,
                                    Stroke::new(1.0, gstyle.outline),
                                    egui::StrokeKind::Inside,
                                );
                                let inner_rect = body_rect.shrink(pad);
                                let mut child = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(inner_rect)
                                        .layout(Layout::top_down(Align::Min)),
                                );
                                child.spacing_mut().item_spacing = vec2(0.0, gap);
                                for &(kind, label) in ADDED_FIELD_KINDS {
                                    if paint_add_field_option(&mut child, label, menu_width, &gstyle)
                                        .clicked()
                                    {
                                        chosen_kind = Some(kind);
                                    }
                                }
                                body_rect
                            });
                        if let Some(kind) = chosen_kind {
                            self.add_custom_field(kind);
                            self.add_field_menu_open = false;
                        } else if !toggled_this_frame {
                            let clicked_outside = ctx.input(|i| {
                                i.pointer.any_pressed()
                                    && i.pointer.interact_pos().is_some_and(|p| {
                                        !area_resp.inner.contains(p) && !add_resp.rect.contains(p)
                                    })
                            });
                            if clicked_outside {
                                self.add_field_menu_open = false;
                            }
                        }
                    }
                    if self.kind == EntryKind::Request && ui.add(Button::new("Decline")).clicked() {
                        outcome = Some(EntryAnswer::Declined);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                Button::new("Save")
                                    .selected(true)
                                    .light(button_light_on())
                                    .modules(ACTION_MODULES),
                            )
                            .clicked()
                        {
                            want_save = true;
                        }
                        if ui.add(Button::new("Cancel").modules(ACTION_MODULES)).clicked() {
                            outcome = Some(EntryAnswer::Cancelled);
                        }
                    });
                });
            });

        let body_frame = egui::Frame::central_panel(&ctx.global_style())
            .fill(panel_fill)
            .inner_margin(Margin {
                left: PANEL_MARGIN_X,
                right: PANEL_MARGIN_X,
                top: 18,
                bottom: 12,
            });
        let mut edited = false;
        let mut multiline_focused = false;
        egui::CentralPanel::default()
            .frame(body_frame)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.title)
                            .heading()
                            .strong()
                            .color(text_color),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !self.workspace_label.is_empty() {
                            ui.label(RichText::new(&self.workspace_label).small().color(muted));
                        }
                        if self.protected {
                            ui.label(
                                RichText::new("Passphrase protected")
                                    .small()
                                    .color(button_light_on()),
                            );
                        }
                    });
                });
                if !self.subtitle.is_empty() {
                    ui.label(RichText::new(&self.subtitle).color(muted));
                }
                paint_divider(ui, hairline);

                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let row_w = ui.available_width();
                        let label_w = measure_label_column_width(
                            ui,
                            self.primary
                                .iter()
                                .map(|r| (r.label.as_str(), r.required))
                                .chain(self.protected.then_some([
                                    ("Passphrase", true),
                                    ("Confirm", true),
                                ]).into_iter().flatten()),
                            !self.added.is_empty(),
                            row_w,
                        );

                        for (idx, row) in self.primary.iter_mut().enumerate() {
                            ui.push_id(("primary", idx), |ui| {
                                let (row_changed, row_multiline_focus) = paint_primary_row(
                                    ui,
                                    row,
                                    label_w,
                                    muted,
                                    &mut self.focus_first,
                                );
                                edited |= row_changed;
                                multiline_focused |= row_multiline_focus;
                            });
                        }

                        if !self.added.is_empty() {
                            paint_divider(ui, hairline);
                            let mut remove_idx = None;
                            for (idx, row) in self.added.iter_mut().enumerate() {
                                ui.push_id(("added", row.id), |ui| {
                                    let (row_changed, remove, row_multiline_focus) =
                                        paint_added_row(ui, row, label_w, &mut self.focus_added_id);
                                    edited |= row_changed;
                                    multiline_focused |= row_multiline_focus;
                                    if remove {
                                        remove_idx = Some(idx);
                                    }
                                });
                            }
                            if let Some(idx) = remove_idx {
                                self.added.remove(idx);
                                edited = true;
                            }
                        }

                        if self.protected {
                            paint_divider(ui, hairline);
                            ui.label(
                                RichText::new("Local protection passphrase")
                                    .small()
                                    .color(muted),
                            );
                            let masked = !self.protection_revealed;
                            ui.push_id("protection_pass", |ui| {
                                ui.horizontal(|ui| {
                                    paint_row_label_cell(ui, label_w, 36.0, "Passphrase *");
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let toggle_label = if self.protection_revealed {
                                            "Hide"
                                        } else {
                                            "Show"
                                        };
                                        ui.add(
                                            Button::new(toggle_label)
                                                .on(&mut self.protection_revealed)
                                                .modules(TOGGLE_MODULES),
                                        );
                                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                            let resp = ui.add(
                                                TextField::singleline(&mut *self.protection)
                                                    .password(masked)
                                                    .hint("Choose passphrase"),
                                            );
                                            if resp.changed() {
                                                edited = true;
                                            }
                                        });
                                    });
                                });
                            });
                            ui.push_id("protection_confirm", |ui| {
                                ui.horizontal(|ui| {
                                    paint_row_label_cell(ui, label_w, 36.0, "Confirm *");
                                    let resp = ui.add(
                                        TextField::singleline(&mut *self.protection_confirm)
                                            .password(masked)
                                            .hint("Re-enter passphrase"),
                                    );
                                    if resp.changed() {
                                        edited = true;
                                    }
                                });
                            });
                        }
                    });
            });

        if edited {
            self.error = None;
        }
        if !multiline_focused
            && !self.add_field_menu_open
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter))
        {
            want_save = true;
        }
        if outcome.is_none() && want_save {
            outcome = self.try_build_submit();
        }

        outcome
    }

    fn try_build_submit(&mut self) -> Option<EntryAnswer> {
        for row in &self.primary {
            if row.required && row.kind.is_none() {
                self.error = Some(format!(
                    "\"{}\" uses an unsupported field role and cannot be saved.",
                    row.label
                ));
                return None;
            }
            if row.required && row.value.is_empty() {
                self.error = Some(format!("Enter {} before saving.", row.label));
                return None;
            }
        }
        for row in &self.added {
            let trimmed = row.name.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 160 || trimmed.chars().any(char::is_control) {
                self.error = Some("Give every added field a name, or remove it.".to_owned());
                return None;
            }
            if row.value.is_empty() {
                self.error = Some(format!("Enter a value for \"{}\", or remove it.", trimmed));
                return None;
            }
        }
        if self.protected {
            if self.protection.is_empty() {
                self.error = Some("Enter a protection passphrase before saving.".to_owned());
                return None;
            }
            if *self.protection != *self.protection_confirm {
                self.error = Some("Passphrase confirmation does not match.".to_owned());
                return None;
            }
        }

        let added: Vec<AddedEntryField> = self
            .added
            .drain(..)
            .map(|row| AddedEntryField {
                name: row.name.trim().to_owned(),
                kind: row.kind,
                value: row.value,
            })
            .collect();

        let mut value = match self.kind {
            EntryKind::Login => {
                let mut iter = self.primary.drain(..);
                let username = iter
                    .next()
                    .map(|r| r.value)
                    .unwrap_or_else(|| Zeroizing::new(String::new()));
                let password = iter
                    .next()
                    .map(|r| r.value)
                    .unwrap_or_else(|| Zeroizing::new(String::new()));
                EntryValue::login(username, password).with_added_fields(added)
            }
            EntryKind::Secret => {
                let secret = self
                    .primary
                    .drain(..)
                    .next()
                    .map(|r| r.value)
                    .unwrap_or_else(|| Zeroizing::new(String::new()));
                EntryValue::secret(secret).with_added_fields(added)
            }
            EntryKind::Request => {
                let provided: Vec<ProvidedEntryField> = self
                    .primary
                    .drain(..)
                    .filter_map(|row| {
                        let id = row.field_id?;
                        if row.kind.is_none() || row.value.is_empty() {
                            return None;
                        }
                        Some(ProvidedEntryField {
                            field: id,
                            value: row.value,
                        })
                    })
                    .collect();
                EntryValue::request(provided, added)
            }
        };

        if self.protected {
            let pass = std::mem::replace(&mut self.protection, Zeroizing::new(String::new()));
            self.protection_confirm = Zeroizing::new(String::new());
            value = value.with_protection(pass);
        }

        Some(EntryAnswer::Submit(value))
    }
}

fn measure_label_column_width<'a>(
    ui: &Ui,
    labels: impl IntoIterator<Item = (&'a str, bool)>,
    has_added: bool,
    row_w: f32,
) -> f32 {
    let style = ui.style();
    let font_id = style
        .text_styles
        .get(&egui::TextStyle::Name("LCD".into()))
        .cloned()
        .unwrap_or_else(|| egui::TextStyle::Monospace.resolve(style));
    let mut widest = 0.0_f32;
    ui.fonts_mut(|fonts| {
        for (name, required) in labels {
            let text = if required {
                format!("{name} *")
            } else {
                name.to_owned()
            };
            let w = fonts
                .layout_no_wrap(text, font_id.clone(), egui::Color32::TRANSPARENT)
                .size()
                .x;
            widest = widest.max(w);
        }
    });
    let base = (widest + 16.0).clamp(116.0, 188.0);
    if has_added {
        base.max(208.0).min((row_w * 0.38).max(200.0))
    } else {
        base.min((row_w * 0.36).max(116.0))
    }
}

fn paint_row_label_cell(ui: &mut Ui, label_w: f32, row_h: f32, label: &str) {
    ui.allocate_ui_with_layout(
        vec2(label_w, row_h),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_size(vec2(label_w, row_h));
            row_label(ui, label);
        },
    );
}

fn paint_divider(ui: &mut Ui, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter()
        .line_segment([rect.left_center(), rect.right_center()], Stroke::new(1.0_f32, color));
}

fn paint_primary_row(
    ui: &mut Ui,
    row: &mut PrimaryRow,
    label_w: f32,
    muted: egui::Color32,
    focus_first: &mut bool,
) -> (bool, bool) {
    let mut changed = false;
    let mut multiline_focused = false;
    let multiline = row.kind == Some(FieldKind::Notes);
    let row_h = if multiline { 76.0 } else { 36.0 };

    ui.horizontal(|ui| {
        let label = if row.required {
            format!("{} *", row.label)
        } else {
            row.label.clone()
        };
        paint_row_label_cell(ui, label_w, row_h, &label);

        if row.kind.is_none() {
            ui.label(RichText::new("Unsupported field role").color(muted));
            return;
        }

        if row.concealed {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let toggle = if row.revealed { "Hide" } else { "Show" };
                ui.add(
                    Button::new(toggle)
                        .on(&mut row.revealed)
                        .modules(TOGGLE_MODULES),
                );
                let masked = !row.revealed;
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let resp = ui.add(
                        TextField::singleline(&mut *row.value)
                            .password(masked)
                            .hint(&row.hint),
                    );
                    if *focus_first {
                        resp.request_focus();
                        *focus_first = false;
                    }
                    if resp.changed() {
                        changed = true;
                    }
                });
            });
        } else {
            let widget = if multiline {
                TextField::multiline(&mut *row.value)
                    .rows(3)
                    .max_rows(5)
                    .hint(&row.hint)
            } else {
                TextField::singleline(&mut *row.value).hint(&row.hint)
            };
            let resp = ui.add(widget);
            if *focus_first {
                resp.request_focus();
                *focus_first = false;
            }
            if multiline && resp.has_focus() {
                multiline_focused = true;
            }
            if resp.changed() {
                changed = true;
            }
        }
    });
    (changed, multiline_focused)
}

fn paint_add_field_option(
    ui: &mut Ui,
    label: &str,
    width: f32,
    gstyle: &GorbieButtonStyle,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let highlighted = response.hovered() || response.has_focus();
        if highlighted {
            let hover_fill = blend(gstyle.fill, gstyle.accent, 0.14);
            ui.painter()
                .rect_filled(rect, CornerRadius::ZERO, hover_fill);
            let bar = egui::Rect::from_min_size(rect.min, vec2(3.0, rect.height()));
            ui.painter()
                .rect_filled(bar, CornerRadius::ZERO, gstyle.accent);
        }
        let font_id = egui::TextStyle::Button.resolve(ui.style());
        let text_color = ui.visuals().text_color();
        ui.painter().text(
            pos2(rect.left() + 10.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            font_id,
            text_color,
        );
    }
    response
}

fn paint_added_row(
    ui: &mut Ui,
    row: &mut AddedRow,
    label_w: f32,
    focus_added_id: &mut Option<u64>,
) -> (bool, bool, bool) {
    let mut changed = false;
    let mut remove = false;
    let mut multiline_focused = false;
    let concealed = row.kind.concealed();
    let multiline = row.kind == FieldKind::Notes;
    let row_h = if multiline { 76.0 } else { 36.0 };
    let value_hint = field_hint(row.kind);

    ui.horizontal(|ui| {
        // Left column: remove (`×`) and field name, matching the primary label
        // column width so `Show`/`Hide` align cleanly on the right.
        ui.allocate_ui_with_layout(
            vec2(label_w, row_h),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_min_size(vec2(label_w, row_h));
                if ui.add(Button::new("×").modules(REMOVE_MODULES)).clicked() {
                    remove = true;
                }
                let name_resp = ui.add(TextField::singleline(&mut row.name).hint("Field name"));
                if *focus_added_id == Some(row.id) {
                    name_resp.request_focus();
                    *focus_added_id = None;
                }
                if name_resp.changed() {
                    changed = true;
                }
            },
        );

        // Right column: value + optional Show/Hide, flush to the right margin and aligned
        // with primary concealed rows.
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if concealed {
                let toggle = if row.revealed { "Hide" } else { "Show" };
                ui.add(
                    Button::new(toggle)
                        .on(&mut row.revealed)
                        .modules(TOGGLE_MODULES),
                );
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let widget = if multiline {
                    TextField::multiline(&mut *row.value)
                        .rows(3)
                        .max_rows(5)
                        .hint(value_hint)
                } else {
                    TextField::singleline(&mut *row.value)
                        .password(concealed && !row.revealed)
                        .hint(value_hint)
                };
                let resp = ui.add(widget);
                if multiline && resp.has_focus() {
                    multiline_focused = true;
                }
                if resp.changed() {
                    changed = true;
                }
            });
        });
    });
    (changed, remove, multiline_focused)
}

/// One live egui/winit Secrets window owned by `App` on the main event loop.
pub(crate) struct SecretEntryWindow {
    window: Arc<Window>,
    state: egui_winit::State,
    painter: Painter,
    repaint: Arc<Mutex<Option<Instant>>>,
    prompt: Option<SecretPrompt>,
    form: SecretFormState,
    last_added_len: usize,
}

fn schedule_repaints(
    context: &egui::Context,
    wake: Box<dyn Fn() + Send + Sync>,
) -> Arc<Mutex<Option<Instant>>> {
    let repaint = Arc::new(Mutex::new(None::<Instant>));
    let scheduled = repaint.clone();
    context.set_request_repaint_callback(move |request| {
        let Some(deadline) = Instant::now().checked_add(request.delay) else {
            return;
        };
        let mut pending = scheduled.lock().unwrap_or_else(|e| e.into_inner());
        if pending.is_some_and(|old| old <= deadline) {
            return;
        }
        *pending = Some(deadline);
        drop(pending);
        wake();
    });
    repaint
}

impl SecretEntryWindow {
    pub(crate) fn open(
        event_loop: &ActiveEventLoop,
        prompt: SecretPrompt,
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Self, (SecretPrompt, String)> {
        if prompt.is_cancelled() {
            return Err((prompt, "secret entry cancelled before opening".into()));
        }
        let form = SecretFormState::new(&prompt.request);
        let initial_height = form.preferred_height();
        let attributes = Window::default_attributes()
            .with_title("Erlkönig · Secrets")
            .with_inner_size(winit::dpi::LogicalSize::new(WINDOW_WIDTH, initial_height))
            .with_min_inner_size(winit::dpi::LogicalSize::new(
                WINDOW_MIN_WIDTH,
                WINDOW_MIN_HEIGHT,
            ));
        #[cfg(target_os = "linux")]
        let attributes = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            let attributes = WindowAttributesExtWayland::with_name(attributes, "ai.erlkonig.app", "");
            WindowAttributesExtX11::with_name(attributes, "ai.erlkonig.app", "Erlkonig")
        };
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                return Err((
                    prompt,
                    format!("Cannot create the Secrets window: {error}"),
                ));
            }
        };
        let context = egui::Context::default();
        context.set_fonts(industrial_fonts());
        context.set_style_of(egui::Theme::Light, industrial_light());
        context.set_style_of(egui::Theme::Dark, industrial_dark());

        let mut configuration = WgpuConfiguration::default();
        if let WgpuSetup::CreateNew(setup) = &mut configuration.wgpu_setup {
            setup.power_preference = egui_wgpu::wgpu::PowerPreference::LowPower;
            setup.display_handle = Some(Box::new(event_loop.owned_display_handle()));
        }
        let mut painter = pollster::block_on(Painter::new(
            context.clone(),
            configuration,
            false,
            RendererOptions::default(),
        ));
        if let Err(error) =
            pollster::block_on(painter.set_window(ViewportId::ROOT, Some(window.clone())))
        {
            return Err((
                prompt,
                format!("Cannot draw the Secrets window: {error}"),
            ));
        }
        let repaint = schedule_repaints(&context, wake);
        let state = egui_winit::State::new(
            context,
            ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            window.theme(),
            painter.max_texture_side(),
        );
        window.focus_window();
        window.request_redraw();
        Ok(Self {
            window,
            state,
            painter,
            repaint,
            prompt: Some(prompt),
            form,
            last_added_len: 0,
        })
    }

    pub(crate) fn finished(&self) -> bool {
        self.prompt.is_none()
    }

    pub(crate) fn poll_cancelled(&mut self, terminate: bool) -> bool {
        if let Some(prompt) = &self.prompt {
            if terminate || prompt.is_cancelled() {
                self.finish(EntryAnswer::Cancelled);
            }
        }
        self.finished()
    }

    pub(crate) fn stop(&mut self) {
        self.finish(EntryAnswer::Cancelled);
    }

    fn finish(&mut self, answer: EntryAnswer) {
        if let Some(prompt) = self.prompt.take() {
            prompt.answer(answer);
        }
    }

    pub(crate) fn next_wake(&self, normal: Instant) -> Instant {
        // Bound wake interval to 100 ms so prompt deadlines and SIGTERM are
        // observed promptly even while the form sits idle.
        let cap = Instant::now() + Duration::from_millis(100);
        let mut due = normal.min(cap);
        let mut pending = self.repaint.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(deadline) = *pending {
            if deadline <= Instant::now() {
                *pending = None;
                self.window.request_redraw();
            } else {
                due = due.min(deadline);
            }
        }
        due
    }

    pub(crate) fn on_event(&mut self, id: WindowId, event: &WindowEvent) -> bool {
        if self.window.id() != id {
            return false;
        }
        if self.prompt.is_none() {
            return true;
        }
        let mut close = matches!(event, WindowEvent::CloseRequested);
        let mut repaint = false;
        if let WindowEvent::Resized(size) = event {
            if let (Some(width), Some(height)) =
                (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            {
                self.painter.on_window_resized(ViewportId::ROOT, width, height);
            }
            repaint = true;
        }
        if matches!(event, WindowEvent::RedrawRequested) {
            if self.paint() {
                close = true;
            }
        } else {
            let response = self.state.on_window_event(&self.window, event);
            repaint |= response.repaint;
        }
        if repaint && !close {
            self.window.request_redraw();
        }
        if close {
            self.finish(EntryAnswer::Cancelled);
        }
        true
    }

    fn paint(&mut self) -> bool {
        self.repaint.lock().unwrap_or_else(|e| e.into_inner()).take();
        if self
            .prompt
            .as_ref()
            .is_none_or(SecretPrompt::is_cancelled)
        {
            self.finish(EntryAnswer::Cancelled);
            return true;
        }
        let input = self.state.take_egui_input(&self.window);
        let context = self.state.egui_ctx().clone();
        let mut answer = None;
        let output = context.run(input, |ctx| {
            answer = self.form.show(ctx);
        });
        self.state
            .handle_platform_output(&self.window, output.platform_output);
        let primitives = context.tessellate(output.shapes, output.pixels_per_point);
        self.painter.paint_and_update_textures(
            ViewportId::ROOT,
            output.pixels_per_point,
            egui::Rgba::from(context.global_style().visuals.panel_fill).to_array(),
            &primitives,
            &output.textures_delta,
            Vec::new(),
        );
        if let Some(answer) = answer {
            self.finish(answer);
            return true;
        }
        if self.form.added.len() > self.last_added_len {
            let scale = self.window.scale_factor();
            let current = self.window.inner_size().to_logical::<f32>(scale);
            let target_h = self.form.preferred_height();
            if current.height + 4.0 < target_h {
                let _ = self
                    .window
                    .request_inner_size(winit::dpi::LogicalSize::new(current.width, target_h));
            }
        }
        self.last_added_len = self.form.added.len();
        output.viewport_output.get(&ViewportId::ROOT).is_some_and(|vp| {
            vp.commands
                .iter()
                .any(|command| matches!(command, egui::ViewportCommand::Close))
        })
    }
}

impl Drop for SecretEntryWindow {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Outcome of one frame of [`UnlockFormState`].
pub enum UnlockAction {
    Attempt(Zeroizing<String>),
    Cancel,
}

/// Pure Lissajous/egui state for one request-scoped protected secret unlock.
/// Deliberately neither `Debug` nor `Clone`; passphrase clears on submit/drop.
pub struct UnlockFormState {
    workspace_label: String,
    item_label: String,
    action_summary: String,
    secret_prefix: String,
    passphrase: Zeroizing<String>,
    revealed: bool,
    error: Option<String>,
    focus_input: bool,
}

impl UnlockFormState {
    pub fn from_prompt(prompt: &ProtectedPrompt) -> Self {
        Self::new(
            &prompt.workspace_label,
            prompt.request.label(),
            &purpose_summary(prompt.request.purpose()),
            &format!("{}", prompt.request.secret())
                .chars()
                .take(12)
                .collect::<String>(),
        )
    }

    pub fn new(
        workspace_label: &str,
        item_label: &str,
        action_summary: &str,
        secret_prefix: &str,
    ) -> Self {
        Self {
            workspace_label: bounded_line(workspace_label, 64),
            item_label: bounded_line(item_label, 80),
            action_summary: bounded_line(action_summary, 96),
            secret_prefix: bounded_line(secret_prefix, 16),
            passphrase: Zeroizing::new(String::new()),
            revealed: false,
            error: None,
            focus_input: true,
        }
    }

    pub fn reject_attempt(&mut self, message: impl Into<String>) {
        self.passphrase = Zeroizing::new(String::new());
        self.error = Some(message.into());
        self.focus_input = true;
    }

    pub fn show(&mut self, ctx: &egui::Context) -> Option<UnlockAction> {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            return Some(UnlockAction::Cancel);
        }
        let submit_shortcut = ctx.input_mut(|i| {
            i.consume_key(egui::Modifiers::COMMAND, Key::Enter)
                || i.consume_key(egui::Modifiers::NONE, Key::Enter)
        });

        let panel_fill = ctx.global_style().visuals.panel_fill;
        let hairline = ctx.global_style().visuals.widgets.noninteractive.bg_stroke.color;
        let text_color = ctx.global_style().visuals.text_color();
        let muted = blend(text_color, panel_fill, 0.45);

        let mut outcome = None;
        let mut want_unlock = submit_shortcut;
        let footer_frame = egui::Frame::side_top_panel(&ctx.global_style())
            .fill(panel_fill)
            .stroke(Stroke::NONE)
            .inner_margin(Margin {
                left: PANEL_MARGIN_X,
                right: PANEL_MARGIN_X,
                top: 0,
                bottom: 18,
            });
        egui::TopBottomPanel::bottom("secret_unlock_footer")
            .frame(footer_frame)
            .min_height(68.0)
            .show_separator_line(false)
            .show(ctx, |ui| {
                paint_divider(ui, hairline);
                if let Some(error) = &self.error {
                    ui.label(RichText::new(error).color(button_light_on()));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            Button::new("Unlock")
                                .selected(true)
                                .light(button_light_on())
                                .modules(ACTION_MODULES),
                        )
                        .clicked()
                    {
                        want_unlock = true;
                    }
                    if ui.add(Button::new("Cancel").modules(ACTION_MODULES)).clicked() {
                        outcome = Some(UnlockAction::Cancel);
                    }
                });
            });

        let body_frame = egui::Frame::central_panel(&ctx.global_style())
            .fill(panel_fill)
            .inner_margin(Margin {
                left: PANEL_MARGIN_X,
                right: PANEL_MARGIN_X,
                top: 18,
                bottom: 12,
            });
        let mut edited = false;
        egui::CentralPanel::default()
            .frame(body_frame)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Unlock protected secret")
                            .heading()
                            .strong()
                            .color(text_color),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !self.workspace_label.is_empty() {
                            ui.label(RichText::new(&self.workspace_label).small().color(muted));
                        }
                    });
                });
                ui.label(
                    RichText::new(format!("{} · {}", self.item_label, self.action_summary))
                        .color(text_color),
                );
                ui.label(
                    RichText::new(format!(
                        "Secret {}… · one-time read; vault stays locked.",
                        self.secret_prefix
                    ))
                    .small()
                    .color(muted),
                );
                paint_divider(ui, hairline);

                let row_w = ui.available_width();
                let label_w =
                    measure_label_column_width(ui, [("Passphrase", true)], false, row_w);
                ui.horizontal(|ui| {
                    paint_row_label_cell(ui, label_w, 36.0, "Passphrase *");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let toggle = if self.revealed { "Hide" } else { "Show" };
                        ui.add(
                            Button::new(toggle)
                                .on(&mut self.revealed)
                                .modules(TOGGLE_MODULES),
                        );
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let resp = ui.add(
                                TextField::singleline(&mut *self.passphrase)
                                    .password(!self.revealed)
                                    .hint("Enter app passphrase"),
                            );
                            if self.focus_input {
                                resp.request_focus();
                                self.focus_input = false;
                            }
                            if resp.changed() {
                                edited = true;
                            }
                        });
                    });
                });
            });

        if edited {
            self.error = None;
        }
        if outcome.is_none() && want_unlock {
            if self.passphrase.is_empty() || self.passphrase.len() > 1024 {
                self.error = Some("Enter a passphrase (1–1024 bytes).".to_owned());
            } else {
                let pass =
                    std::mem::replace(&mut self.passphrase, Zeroizing::new(String::new()));
                outcome = Some(UnlockAction::Attempt(pass));
            }
        }

        outcome
    }
}

/// One live egui/winit window for one pending [`ProtectedPrompt`].
pub(crate) struct UnlockSecretWindow {
    window: Arc<Window>,
    state: egui_winit::State,
    painter: Painter,
    repaint: Arc<Mutex<Option<Instant>>>,
    prompt: Option<ProtectedPrompt>,
    form: UnlockFormState,
}

impl UnlockSecretWindow {
    pub(crate) fn open(
        event_loop: &ActiveEventLoop,
        prompt: ProtectedPrompt,
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Self, (ProtectedPrompt, String)> {
        if prompt.cancellation.is_cancelled() {
            return Err((prompt, "protected access cancelled before opening".into()));
        }
        let attributes = Window::default_attributes()
            .with_title("Erlkönig · Unlock secret")
            .with_inner_size(winit::dpi::LogicalSize::new(UNLOCK_WIDTH, UNLOCK_HEIGHT))
            .with_min_inner_size(winit::dpi::LogicalSize::new(
                UNLOCK_MIN_WIDTH,
                UNLOCK_MIN_HEIGHT,
            ));
        #[cfg(target_os = "linux")]
        let attributes = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            let attributes = WindowAttributesExtWayland::with_name(attributes, "ai.erlkonig.app", "");
            WindowAttributesExtX11::with_name(attributes, "ai.erlkonig.app", "Erlkonig")
        };
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                return Err((prompt, format!("Cannot create the Unlock window: {error}")));
            }
        };
        let context = egui::Context::default();
        context.set_fonts(industrial_fonts());
        context.set_style_of(egui::Theme::Light, industrial_light());
        context.set_style_of(egui::Theme::Dark, industrial_dark());

        let mut configuration = WgpuConfiguration::default();
        if let WgpuSetup::CreateNew(setup) = &mut configuration.wgpu_setup {
            setup.power_preference = egui_wgpu::wgpu::PowerPreference::LowPower;
            setup.display_handle = Some(Box::new(event_loop.owned_display_handle()));
        }
        let mut painter = pollster::block_on(Painter::new(
            context.clone(),
            configuration,
            false,
            RendererOptions::default(),
        ));
        if let Err(error) =
            pollster::block_on(painter.set_window(ViewportId::ROOT, Some(window.clone())))
        {
            return Err((prompt, format!("Cannot draw the Unlock window: {error}")));
        }
        let repaint = schedule_repaints(&context, wake);
        let form = UnlockFormState::from_prompt(&prompt);
        let state = egui_winit::State::new(
            context,
            ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            window.theme(),
            painter.max_texture_side(),
        );
        window.focus_window();
        window.request_redraw();
        Ok(Self {
            window,
            state,
            painter,
            repaint,
            prompt: Some(prompt),
            form,
        })
    }

    pub(crate) fn finished(&self) -> bool {
        self.prompt.is_none()
    }

    pub(crate) fn poll_cancelled(&mut self, terminate: bool) -> bool {
        if let Some(prompt) = &self.prompt {
            if terminate || prompt.cancellation.is_cancelled() {
                self.cancel();
            }
        }
        self.finished()
    }

    pub(crate) fn stop(&mut self) {
        self.cancel();
    }

    fn cancel(&mut self) {
        // Dropping ProtectedPrompt cancels its token and replies Cancelled.
        let _ = self.prompt.take();
    }

    pub(crate) fn next_wake(&self, normal: Instant) -> Instant {
        let cap = Instant::now() + Duration::from_millis(100);
        let mut due = normal.min(cap);
        let mut pending = self.repaint.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(deadline) = *pending {
            if deadline <= Instant::now() {
                *pending = None;
                self.window.request_redraw();
            } else {
                due = due.min(deadline);
            }
        }
        due
    }

    pub(crate) fn on_event(&mut self, id: WindowId, event: &WindowEvent) -> bool {
        if self.window.id() != id {
            return false;
        }
        if self.prompt.is_none() {
            return true;
        }
        let mut close = matches!(event, WindowEvent::CloseRequested);
        let mut repaint = false;
        if let WindowEvent::Resized(size) = event {
            if let (Some(width), Some(height)) =
                (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            {
                self.painter.on_window_resized(ViewportId::ROOT, width, height);
            }
            repaint = true;
        }
        if matches!(event, WindowEvent::RedrawRequested) {
            if self.paint() {
                close = true;
            }
        } else {
            let response = self.state.on_window_event(&self.window, event);
            repaint |= response.repaint;
        }
        if repaint && !close {
            self.window.request_redraw();
        }
        if close {
            self.cancel();
        }
        true
    }

    fn paint(&mut self) -> bool {
        self.repaint.lock().unwrap_or_else(|e| e.into_inner()).take();
        if self
            .prompt
            .as_ref()
            .is_none_or(|p| p.cancellation.is_cancelled())
        {
            self.cancel();
            return true;
        }
        let input = self.state.take_egui_input(&self.window);
        let context = self.state.egui_ctx().clone();
        let mut action = None;
        let output = context.run(input, |ctx| {
            action = self.form.show(ctx);
        });
        self.state
            .handle_platform_output(&self.window, output.platform_output);
        let primitives = context.tessellate(output.shapes, output.pixels_per_point);
        self.painter.paint_and_update_textures(
            ViewportId::ROOT,
            output.pixels_per_point,
            egui::Rgba::from(context.global_style().visuals.panel_fill).to_array(),
            &primitives,
            &output.textures_delta,
            Vec::new(),
        );
        match action {
            Some(UnlockAction::Cancel) => {
                self.cancel();
                return true;
            }
            Some(UnlockAction::Attempt(passphrase)) => {
                if let Some(prompt) = self.prompt.as_ref() {
                    if prompt.cancellation.is_cancelled() {
                        self.cancel();
                        return true;
                    }
                    match prompt.request.unlock_password(passphrase.as_bytes()) {
                        Ok(unlocked) => {
                            if let Some(prompt) = self.prompt.take() {
                                prompt.answer(Ok(unlocked));
                            }
                            return true;
                        }
                        Err(_) => {
                            self.form
                                .reject_attempt("Incorrect passphrase — try again.");
                            self.window.request_redraw();
                        }
                    }
                }
            }
            None => {}
        }
        output.viewport_output.get(&ViewportId::ROOT).is_some_and(|vp| {
            vp.commands
                .iter()
                .any(|command| matches!(command, egui::ViewportCommand::Close))
        })
    }
}

impl Drop for UnlockSecretWindow {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use erlkonig_core::secret_entry::RequestedEntryField;

    fn painted_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::Shape::Vec(children) => {
                    for c in children {
                        walk(c, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    fn run_frame(
        ctx: &egui::Context,
        form: &mut SecretFormState,
        events: Vec<egui::Event>,
    ) -> (Option<EntryAnswer>, egui::FullOutput) {
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            vec2(WINDOW_WIDTH, form.preferred_height()),
        ));
        raw.events = events;
        let mut answer = None;
        let output = ctx.run(raw, |ctx| {
            answer = form.show(ctx);
        });
        (answer, output)
    }

    fn painted_text_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, egui::Rect, bool)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect, bool)>) {
            match shape {
                egui::Shape::Text(t) => out.push((
                    t.galley.text().to_owned(),
                    t.visual_bounding_rect(),
                    t.galley.elided,
                )),
                egui::Shape::Vec(children) => {
                    for c in children {
                        walk(c, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    fn painted_filled_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<egui::Rect> {
        fn walk(shape: &egui::Shape, out: &mut Vec<egui::Rect>) {
            match shape {
                egui::Shape::Rect(r) if r.fill != egui::Color32::TRANSPARENT => out.push(r.rect),
                egui::Shape::Vec(children) => {
                    for c in children {
                        walk(c, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    fn setup_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.set_fonts(industrial_fonts());
        ctx.set_style_of(egui::Theme::Light, industrial_light());
        ctx.set_style_of(egui::Theme::Dark, industrial_dark());
        ctx
    }

    #[test]
    fn concealed_paste_added_field_validation_and_submit_work_headlessly() {
        let ctx = setup_ctx();
        let field_token = Id::from_hex("11111111111111111111111111111111").unwrap();
        let field_project = Id::from_hex("22222222222222222222222222222222").unwrap();
        let req = EntryRequest {
            workspace: "TEST".into(),
            workspace_label: "Personal".into(),
            service: "Hetzner Cloud API".into(),
            name: "Hetzner Cloud API".into(),
            kind: EntryKind::Request,
            protected: false,
            reason: Some("Create DNS records for relay.erlkonig.ai".into()),
            request_id: Some(Id::from_hex("33333333333333333333333333333333").unwrap()),
            request_fields: vec![
                RequestedEntryField {
                    id: field_token,
                    name: "API token".into(),
                    kind: Some(FieldKind::CustomSecret),
                    required: true,
                    concealed: true,
                },
                RequestedEntryField {
                    id: field_project,
                    name: "Project".into(),
                    kind: Some(FieldKind::CustomText),
                    required: false,
                    concealed: false,
                },
            ],
        };
        let mut form = SecretFormState::new(&req);

        // Frame 1: focuses first field (API token) automatically.
        let (ans0, out0) = run_frame(&ctx, &mut form, vec![]);
        assert!(ans0.is_none());
        let texts0 = painted_texts(&out0.shapes);
        assert!(texts0.iter().any(|t| t == "Hetzner Cloud API"), "{texts0:?}");
        assert!(
            texts0
                .iter()
                .any(|t| t == "Create DNS records for relay.erlkonig.ai"),
            "{texts0:?}"
        );

        // Submitting while required field is empty shows inline error, does not close.
        let cmd_enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        let (ans_empty, _) = run_frame(&ctx, &mut form, vec![cmd_enter.clone()]);
        assert!(ans_empty.is_none());
        assert!(form.error.as_deref().is_some_and(|e| e.contains("API token")));

        // Frame 2: Paste into focused concealed API token field; plaintext never painted.
        let (ans1, out1) = run_frame(
            &ctx,
            &mut form,
            vec![egui::Event::Paste("htz_live_secret_42\n".into())],
        );
        assert!(ans1.is_none());
        assert_eq!(form.primary[0].value.as_str(), "htz_live_secret_42");
        let texts1 = painted_texts(&out1.shapes);
        assert!(
            texts1.iter().all(|t| !t.contains("htz_live_secret_42")),
            "concealed field leaked plaintext into shapes: {texts1:?}"
        );
        assert!(texts1.iter().any(|t| t == "••••••••••••••••••"), "{texts1:?}");

        // Add a custom field, leave its name empty -> validation rejects cleanly.
        form.add_custom_field(FieldKind::CustomText);
        form.added[0].value = Zeroizing::new("ops@example.test".into());
        let (ans_unnamed, _) = run_frame(&ctx, &mut form, vec![cmd_enter.clone()]);
        assert!(ans_unnamed.is_none());
        assert!(form.error.is_some());

        // Name the added field and submit with Cmd+Enter.
        form.added[0].name = "Account email".into();
        let (ans_ok, _) = run_frame(&ctx, &mut form, vec![cmd_enter]);
        assert!(matches!(ans_ok, Some(EntryAnswer::Submit(_))));
        assert!(form.primary.is_empty());
        assert!(form.added.is_empty());
    }

    #[test]
    fn escape_cancels_and_protected_passphrase_mismatch_blocks_save() {
        let ctx = setup_ctx();
        let req = EntryRequest {
            workspace: "TEST".into(),
            workspace_label: "Personal".into(),
            service: "Example".into(),
            name: "Protected secret".into(),
            kind: EntryKind::Secret,
            protected: true,
            reason: None,
            request_id: None,
            request_fields: Vec::new(),
        };
        let mut form = SecretFormState::new(&req);
        let _ = run_frame(&ctx, &mut form, vec![]);
        let _ = run_frame(
            &ctx,
            &mut form,
            vec![egui::Event::Paste("secret_val".into())],
        );
        form.protection = Zeroizing::new("pass-one".into());
        form.protection_confirm = Zeroizing::new("pass-two".into());

        let cmd_enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        };
        let (ans_bad, _) = run_frame(&ctx, &mut form, vec![cmd_enter.clone()]);
        assert!(ans_bad.is_none());
        assert!(
            form.error
                .as_deref()
                .is_some_and(|e| e.contains("does not match")),
            "{:?}",
            form.error
        );

        // Matching passphrase succeeds.
        form.protection_confirm = Zeroizing::new("pass-one".into());
        let (ans_good, _) = run_frame(&ctx, &mut form, vec![cmd_enter]);
        assert!(matches!(ans_good, Some(EntryAnswer::Submit(_))));

        // Escape cancels cleanly.
        let mut form2 = SecretFormState::new(&req);
        let esc = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (ans_esc, _) = run_frame(&ctx, &mut form2, vec![esc]);
        assert!(matches!(ans_esc, Some(EntryAnswer::Cancelled)));
    }

    #[test]
    fn unlock_form_masks_passphrase_retries_on_failure_and_cancels_on_escape() {
        let ctx = setup_ctx();
        let mut form = UnlockFormState::new(
            "Personal",
            "Hetzner token",
            "Reveal raw plaintext",
            "AABBCCDDEEFF",
        );

        let run_unlock = |form: &mut UnlockFormState, events: Vec<egui::Event>| {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                vec2(UNLOCK_WIDTH, UNLOCK_HEIGHT),
            ));
            raw.events = events;
            let mut action = None;
            let output = ctx.run(raw, |ctx| {
                action = form.show(ctx);
            });
            (action, output)
        };

        // Frame 1 focuses passphrase field.
        let (a0, _) = run_unlock(&mut form, vec![]);
        assert!(a0.is_none());

        // Frame 2 pastes secret passphrase; painted shapes must contain bullets only.
        let (a1, out1) = run_unlock(
            &mut form,
            vec![egui::Event::Paste("wrong-pass\n".into())],
        );
        assert!(a1.is_none());
        let texts1 = painted_texts(&out1.shapes);
        assert!(
            texts1.iter().all(|t| !t.contains("wrong-pass")),
            "unlock passphrase leaked into shapes: {texts1:?}"
        );
        assert!(texts1.iter().any(|t| t == "••••••••••"), "{texts1:?}");

        // Enter submits Attempt and clears internal buffer.
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (a2, _) = run_unlock(&mut form, vec![enter]);
        match a2 {
            Some(UnlockAction::Attempt(pass)) => assert_eq!(pass.as_str(), "wrong-pass"),
            _ => panic!("expected Attempt"),
        }
        assert!(form.passphrase.is_empty());

        // Rejecting the attempt sets inline error and keeps form usable for retry.
        form.reject_attempt("Incorrect passphrase — try again.");
        let (_, out3) = run_unlock(&mut form, vec![]);
        assert!(
            painted_texts(&out3.shapes)
                .iter()
                .any(|t| t.contains("Incorrect passphrase")),
            "expected inline retry error"
        );

        // Escape cancels cleanly.
        let esc = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (a4, _) = run_unlock(&mut form, vec![esc]);
        assert!(matches!(a4, Some(UnlockAction::Cancel)));
    }

    #[test]
    fn login_form_layout_has_no_truncation_aligned_columns_and_clean_bottom_margin() {
        let ctx = setup_ctx();
        let req = EntryRequest {
            workspace: "PERSONAL".into(),
            workspace_label: "Personal".into(),
            service: "mail".into(),
            name: "Alice – Mail-Login".into(),
            kind: EntryKind::Login,
            protected: false,
            reason: None,
            request_id: None,
            request_fields: Vec::new(),
        };
        let mut form = SecretFormState::new(&req);
        let h = form.preferred_height();
        assert!(
            (250.0..=310.0).contains(&h),
            "2-field login should be compact, got {h}"
        );

        // Two frames so egui settles panel sizes and text layouts.
        let _ = run_frame(&ctx, &mut form, vec![]);
        let (_, out) = run_frame(&ctx, &mut form, vec![]);

        let texts = painted_text_rects(&out.shapes);
        let all_strings: Vec<&str> = texts.iter().map(|(s, _, _)| s.as_str()).collect();

        // 1. Every control label renders verbatim — zero ellipsis truncation ("Sh...").
        for expected in ["Show", "+ Add field ▾", "Cancel", "Save", "Username *", "Password *"] {
            assert!(
                all_strings.contains(&expected),
                "expected untruncated label {expected:?} in {all_strings:?}"
            );
        }
        for (text, _, elided) in &texts {
            assert!(
                !*elided,
                "control label {text:?} was elided/truncated (galley.elided == true)"
            );
        }

        // 2. Both primary field placeholders start at the exact same left x, and the label
        // column holds its reserved width (>= 116 px) rather than shrinking to text width.
        let user_hint = texts
            .iter()
            .find(|(s, _, _)| s == "Username or email")
            .expect("username hint")
            .1;
        let pass_hint = texts
            .iter()
            .find(|(s, _, _)| s == "Password")
            .expect("password hint")
            .1;
        assert!(
            user_hint.left() >= f32::from(PANEL_MARGIN_X) + 116.0,
            "label column collapsed below reserved min width: user_hint={user_hint:?}"
        );
        assert!(
            (user_hint.left() - pass_hint.left()).abs() <= 1.0,
            "input fields misaligned horizontally: user={:?} pass={:?}",
            user_hint,
            pass_hint
        );

        // 3. Footer buttons sit cleanly inside the window with >= 14 px bottom clearance,
        // and the right margin aligns across header, inputs/Show, and Save.
        let rects = painted_filled_rects(&out.shapes);
        let right_edge_target = WINDOW_WIDTH - f32::from(PANEL_MARGIN_X);
        let max_right = rects
            .iter()
            .filter(|r| r.height() >= 30.0 && r.height() <= 40.0)
            .map(|r| r.right())
            .fold(0.0_f32, f32::max);
        assert!(
            (max_right - right_edge_target).abs() <= 2.5,
            "controls did not reach right margin: max_right={max_right} target={right_edge_target}"
        );

        // Check Username row's LCD field reaches right_edge_target (no 190 px dead gap on right).
        let user_row_right = rects
            .iter()
            .filter(|r| {
                r.height() >= 30.0
                    && r.height() <= 45.0
                    && r.top() <= user_hint.top()
                    && r.bottom() >= user_hint.bottom()
                    && r.width() > 200.0
            })
            .map(|r| r.right())
            .fold(0.0_f32, f32::max);
        assert!(
            (user_row_right - right_edge_target).abs() <= 2.5,
            "username input did not align to right margin: got {user_row_right} vs {right_edge_target}"
        );

        // Check Show button sits flush against the right edge on Password row.
        let show_rect = texts
            .iter()
            .find(|(s, _, _)| s == "Show")
            .expect("Show label")
            .1;
        assert!(
            show_rect.right() > right_edge_target - 40.0,
            "Show button did not align near right margin: {show_rect:?} vs {right_edge_target}"
        );

        // Check footer buttons have full bottom margin (not clipped at window bottom).
        let save_text = texts.iter().find(|(s, _, _)| s == "Save").expect("Save").1;
        assert!(
            save_text.bottom() <= h - 22.0,
            "Save button too close to bottom edge: {save_text:?} in height {h}"
        );

        // 4. Added custom field places "×" on the far left (no per-row type cycler button)
        // so its "Hide"/"Show" button aligns cleanly with Password's "Show" button on the right,
        // with zero truncation.
        form.add_custom_field(FieldKind::CustomSecret);
        form.added[0].revealed = true;
        let _ = run_frame(&ctx, &mut form, vec![]);
        let (_, out_added) = run_frame(&ctx, &mut form, vec![]);
        let added_text_rects = painted_text_rects(&out_added.shapes);
        let added_texts: Vec<&str> = added_text_rects.iter().map(|(s, _, _)| s.as_str()).collect();
        for expected in ["Hide", "×", "Paste or enter secret"] {
            assert!(
                added_texts.contains(&expected),
                "added field control {expected:?} missing: {added_texts:?}"
            );
        }
        assert!(
            !added_texts.contains(&"Secret"),
            "per-row Secret type button should no longer exist: {added_texts:?}"
        );
        for (text, _, elided) in &added_text_rects {
            assert!(
                !*elided,
                "added-row label {text:?} was elided/truncated (galley.elided == true)"
            );
        }
        let remove_rect = added_text_rects
            .iter()
            .find(|(s, _, _)| s == "×")
            .expect("remove button")
            .1;
        let field_name_hint = added_text_rects
            .iter()
            .find(|(s, _, _)| s == "Field name")
            .expect("Field name hint")
            .1;
        assert!(
            remove_rect.right() < field_name_hint.left(),
            "remove button should sit to the left of Field name: remove={remove_rect:?} field_name={field_name_hint:?}"
        );
        let show_rect_added = added_text_rects
            .iter()
            .find(|(s, _, _)| s == "Show")
            .expect("Password Show button")
            .1;
        let hide_rect_added = added_text_rects
            .iter()
            .find(|(s, _, _)| s == "Hide")
            .expect("Added Hide button")
            .1;
        assert!(
            (show_rect_added.center().x - hide_rect_added.center().x).abs() <= 2.0,
            "Show and Hide buttons misaligned horizontally: show={show_rect_added:?} hide={hide_rect_added:?}"
        );
        let added_rects = painted_filled_rects(&out_added.shapes);
        let max_added_right = added_rects
            .iter()
            .filter(|r| r.height() >= 30.0 && r.height() <= 40.0)
            .map(|r| r.right())
            .fold(0.0_f32, f32::max);
        assert!(
            max_added_right <= right_edge_target + 2.5,
            "added row control overflowed right margin: {max_added_right} vs {right_edge_target}"
        );

        // 5. Plain Enter submits a filled single-line Login form.
        form.added.clear();
        form.primary[0].value = Zeroizing::new("alice@example.test".into());
        form.primary[1].value = Zeroizing::new("hunter2".into());
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (ans, _) = run_frame(&ctx, &mut form, vec![enter]);
        assert!(matches!(ans, Some(EntryAnswer::Submit(_))));
    }

    #[test]
    fn add_field_dropdown_picks_kind_opens_above_and_escape_closes_menu_first() {
        let ctx = setup_ctx();
        let req = EntryRequest {
            workspace: "PERSONAL".into(),
            workspace_label: "Personal".into(),
            service: "mail".into(),
            name: "Alice – Mail-Login".into(),
            kind: EntryKind::Login,
            protected: false,
            reason: None,
            request_id: None,
            request_fields: Vec::new(),
        };
        let mut form = SecretFormState::new(&req);

        let click_at = |pos: egui::Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        // Settle initial layout and locate `+ Add field ▾`.
        let _ = run_frame(&ctx, &mut form, vec![]);
        let (_, out0) = run_frame(&ctx, &mut form, vec![]);
        let texts0 = painted_text_rects(&out0.shapes);
        let add_btn_rect = texts0
            .iter()
            .find(|(s, _, _)| s == "+ Add field ▾")
            .expect("+ Add field ▾ button")
            .1;

        // Click `+ Add field ▾` to open dropdown menu above the button.
        let (ans1, _) = run_frame(&ctx, &mut form, click_at(add_btn_rect.center()));
        assert!(ans1.is_none());
        let (_, out_open) = run_frame(&ctx, &mut form, vec![]);
        let open_texts = painted_text_rects(&out_open.shapes);
        let open_labels: Vec<&str> = open_texts.iter().map(|(s, _, _)| s.as_str()).collect();
        assert!(
            open_labels.contains(&"+ Add field ▴"),
            "expected open chevron label in {open_labels:?}"
        );
        for &(_, label) in ADDED_FIELD_KINDS {
            let opt_rect = open_texts
                .iter()
                .find(|(s, _, _)| s == label)
                .unwrap_or_else(|| panic!("menu option {label:?} missing from {open_labels:?}"))
                .1;
            assert!(
                opt_rect.bottom() < add_btn_rect.top(),
                "menu option {label:?} should open above + Add field button: opt={opt_rect:?} btn={add_btn_rect:?}"
            );
        }

        // Check menu background rect is painted 100% opaque (no translucent fade-in bleed).
        let opaque_menu_bg = out_open.shapes.iter().any(|cs| {
            fn has_opaque_tall_rect(shape: &egui::Shape) -> bool {
                match shape {
                    egui::Shape::Rect(r) => {
                        r.fill.a() == 255 && r.rect.height() >= 150.0 && r.rect.width() >= 140.0
                    }
                    egui::Shape::Vec(children) => children.iter().any(has_opaque_tall_rect),
                    _ => false,
                }
            }
            has_opaque_tall_rect(&cs.shape)
        });
        assert!(
            opaque_menu_bg,
            "dropdown menu face should be painted 100% opaque on open"
        );

        // Escape closes only the open dropdown menu, not the entire form.
        let esc = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (ans_esc, _) = run_frame(&ctx, &mut form, vec![esc]);
        assert!(ans_esc.is_none(), "Escape should close dropdown, not cancel form");
        let (_, out_closed) = run_frame(&ctx, &mut form, vec![]);
        let closed_labels = painted_texts(&out_closed.shapes);
        assert!(
            closed_labels.iter().any(|s| s == "+ Add field ▾"),
            "dropdown should be closed after Escape: {closed_labels:?}"
        );

        // Re-open menu and pick "URL" -> adds a non-concealed URL row with no type button.
        let _ = run_frame(&ctx, &mut form, click_at(add_btn_rect.center()));
        let (_, out_open2) = run_frame(&ctx, &mut form, vec![]);
        let url_opt_rect = painted_text_rects(&out_open2.shapes)
            .into_iter()
            .find(|(s, _, _)| s == "URL")
            .expect("URL menu option")
            .1;
        let (ans_pick, _) = run_frame(&ctx, &mut form, click_at(url_opt_rect.center()));
        assert!(ans_pick.is_none());
        let (_, out_after_pick) = run_frame(&ctx, &mut form, vec![]);
        assert_eq!(form.added.len(), 1);
        assert_eq!(form.added[0].kind, FieldKind::Url);
        let after_labels = painted_texts(&out_after_pick.shapes);
        assert!(
            after_labels.iter().any(|s| s == "https://…"),
            "URL row should show URL hint: {after_labels:?}"
        );
        assert!(
            !after_labels.iter().any(|s| s == "URL"),
            "dropdown should close and row should not paint a URL button: {after_labels:?}"
        );
    }
}
