//! Native local entry. Only the returned zeroizing buffers leave this modal;
//! no clipboard reads, logging, storage handles or grants belong to this view.

use block2::RcBlock;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, sel,
};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSBezierPath, NSButton, NSColor, NSFont, NSImage, NSImageView,
    NSModalPanelRunLoopMode, NSPopUpButton, NSScrollView, NSSecureTextField, NSTextField, NSView,
};
use objc2_foundation::{
    NSObject, NSObjectProtocol, NSPoint, NSRect, NSRunLoop, NSSize, NSString, NSTimer,
};
use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use zeroize::Zeroizing;

// Presentation only. Durable field identity and roles stay in Secrets; this
// view preserves requested row order and appends the person's extra rows.
pub(crate) struct Field {
    pub name: String,
    pub kind: String,
    pub concealed: bool,
    pub required: bool,
}

pub(crate) struct Value {
    pub name: Zeroizing<String>,
    pub concealed: bool,
    pub value: Zeroizing<String>,
}

pub(crate) struct Form<'a> {
    pub title: &'a str,
    pub purpose: &'a str,
    pub destination: &'a str,
    pub destination_detail: &'a str,
    pub fields: Vec<Field>,
    pub allow_add: bool,
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

const WIDTH: f64 = 420.0;
const ROW_HEIGHT: f64 = 68.0;

struct Row {
    name: Retained<NSTextField>,
    kind: Retained<NSTextField>,
    choice: Option<Retained<NSPopUpButton>>,
    remove: Option<Retained<NSButton>>,
    input: Retained<NSTextField>,
    concealed: bool,
    required: bool,
}

impl Drop for Row {
    fn drop(&mut self) {
        self.input.setStringValue(&NSString::from_str(""));
        self.name.setStringValue(&NSString::from_str(""));
    }
}

struct FormState {
    rows: RefCell<Vec<Row>>,
    document: Retained<NSView>,
    error: Retained<NSTextField>,
    add: Retained<NSButton>,
    save: Retained<NSButton>,
    cancel: Retained<NSButton>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    struct FormDocument;
    unsafe impl NSObjectProtocol for FormDocument {}
    impl FormDocument {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool { true }
    }
);

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = FormState]
    struct FormController;
    unsafe impl NSObjectProtocol for FormController {}
    impl FormController {
        #[unsafe(method(addField:))]
        fn add_field(&self, _: &NSButton) {
            let row = self.make_row(Field { name: String::new(), kind: "Secret".into(), concealed: true, required: true }, true);
            let focus = row.name.clone();
            self.ivars().rows.borrow_mut().push(row);
            self.relayout();
            focus.scrollRectToVisible(focus.bounds());
            if let Some(window) = focus.window() { window.makeFirstResponder(Some(&focus)); }
            self.ivars().error.setStringValue(&NSString::from_str(""));
        }

        #[unsafe(method(removeField:))]
        fn remove_field(&self, sender: &NSButton) {
            let mut rows = self.ivars().rows.borrow_mut();
            let index = sender.tag() as usize;
            if index >= rows.len() || rows[index].remove.is_none() { return; }
            // End field editing before removing its view from the responder chain.
            if let Some(window) = sender.window() { window.makeFirstResponder(Some(&self.ivars().add)); }
            let row = rows.remove(index);
            row.name.removeFromSuperview();
            row.kind.removeFromSuperview();
            row.input.removeFromSuperview();
            if let Some(choice) = &row.choice { choice.removeFromSuperview(); }
            if let Some(remove) = &row.remove { remove.removeFromSuperview(); }
            drop(row);
            drop(rows);
            self.relayout();
        }

        #[unsafe(method(changeKind:))]
        fn change_kind(&self, sender: &NSPopUpButton) {
            let mut rows = self.ivars().rows.borrow_mut();
            let Some(row) = rows.get_mut(sender.tag() as usize) else { return; };
            let concealed = sender.indexOfSelectedItem() == 0;
            if row.concealed == concealed { return; }
            if let Some(window) = sender.window() { window.makeFirstResponder(Some(sender)); }
            let input = value_field(self.mtm(), concealed);
            input.setStringValue(&row.input.stringValue());
            row.input.setStringValue(&NSString::from_str(""));
            row.input.removeFromSuperview();
            row.input = input;
            row.concealed = concealed;
            self.ivars().document.addSubview(&row.input);
            drop(rows);
            self.relayout();
        }

        #[unsafe(method(saveEntry:))]
        fn save_entry(&self, sender: &NSButton) {
            if let Some(window) = sender.window() { window.makeFirstResponder(Some(sender)); }
            let rows = self.ivars().rows.borrow();
            for row in rows.iter() {
                // Error text is static: values and user-supplied names are never
                // copied into validation messages or diagnostic output.
                let name = Zeroizing::new(row.name.stringValue().to_string());
                let missing_name = name.trim().is_empty();
                let missing_value = row.required && row.input.stringValue().length() == 0;
                if missing_name || missing_value {
                    self.ivars().error.setStringValue(&NSString::from_str(if missing_name {
                        "Give each added field a name."
                    } else { "Fill in the required fields." }));
                    let focus = if missing_name { &row.name } else { &row.input };
                    focus.scrollRectToVisible(focus.bounds());
                    if let Some(window) = focus.window() { window.makeFirstResponder(Some(focus)); }
                    return;
                }
            }
            NSApplication::sharedApplication(self.mtm()).stopModalWithCode(NSAlertFirstButtonReturn);
        }
    }
);

fn value_field(mtm: MainThreadMarker, concealed: bool) -> Retained<NSTextField> {
    if concealed {
        NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm), rect(0.0, 0.0, WIDTH, 24.0))
            .into_super()
    } else {
        NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(0.0, 0.0, WIDTH, 24.0))
    }
}

impl FormController {
    fn make_row(&self, field: Field, extra: bool) -> Row {
        let mtm = self.mtm();
        let name = if extra {
            let name =
                NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(0.0, 0.0, 250.0, 24.0));
            name.setPlaceholderString(Some(&NSString::from_str("Field name")));
            name
        } else {
            NSTextField::labelWithString(&NSString::from_str(&field.name), mtm)
        };
        name.setToolTip(Some(&NSString::from_str(&field.name)));
        let kind = NSTextField::labelWithString(
            &NSString::from_str(&format!(
                "{}{}",
                field.kind,
                if field.required { " · Required" } else { "" }
            )),
            mtm,
        );
        kind.setFont(Some(&NSFont::systemFontOfSize(
            NSFont::smallSystemFontSize(),
        )));
        kind.setTextColor(Some(&NSColor::secondaryLabelColor()));
        let choice = extra.then(|| {
            let choice = NSPopUpButton::initWithFrame_pullsDown(
                NSPopUpButton::alloc(mtm),
                rect(0.0, 0.0, 100.0, 26.0),
                false,
            );
            choice.addItemWithTitle(&NSString::from_str("Secret"));
            choice.addItemWithTitle(&NSString::from_str("Text"));
            unsafe {
                choice.setTarget(Some(self));
                choice.setAction(Some(sel!(changeKind:)));
            }
            choice
        });
        let remove = extra.then(|| unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("−"),
                Some(self),
                Some(sel!(removeField:)),
                mtm,
            )
        });
        if let Some(remove) = &remove {
            remove.setToolTip(Some(&NSString::from_str("Remove this field")));
        }
        let input = value_field(mtm, field.concealed);
        input.setToolTip(Some(&NSString::from_str(&field.name)));
        let row = Row {
            name,
            kind,
            choice,
            remove,
            input,
            concealed: field.concealed,
            required: field.required,
        };
        let document = &self.ivars().document;
        document.addSubview(&row.name);
        document.addSubview(&row.input);
        if let Some(choice) = &row.choice {
            document.addSubview(choice);
        } else {
            document.addSubview(&row.kind);
        }
        if let Some(remove) = &row.remove {
            document.addSubview(remove);
        }
        row
    }

    fn relayout(&self) {
        let rows = self.ivars().rows.borrow();
        self.ivars()
            .document
            .setFrameSize(NSSize::new(WIDTH, rows.len() as f64 * ROW_HEIGHT));
        let mut keys: Vec<&NSView> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let y = i as f64 * ROW_HEIGHT + 2.0;
            row.name.setFrame(rect(
                0.0,
                y,
                if row.choice.is_some() { 250.0 } else { 270.0 },
                24.0,
            ));
            row.kind.setFrame(rect(275.0, y + 2.0, 145.0, 20.0));
            row.input.setFrame(rect(0.0, y + 28.0, WIDTH, 24.0));
            if let Some(choice) = &row.choice {
                choice.setFrame(rect(260.0, y, 108.0, 26.0));
                choice.setTag(i as isize);
                keys.push(&row.name);
                keys.push(choice);
            }
            keys.push(&row.input);
            if let Some(remove) = &row.remove {
                remove.setFrame(rect(380.0, y, 40.0, 24.0));
                remove.setTag(i as isize);
                keys.push(remove);
            }
        }
        if !self.ivars().add.isHidden() {
            keys.push(&self.ivars().add);
        }
        keys.push(&self.ivars().save);
        keys.push(&self.ivars().cancel);
        for i in 0..keys.len() {
            unsafe {
                keys[i].setNextKeyView(Some(keys[(i + 1) % keys.len()]));
            }
        }
    }
}

/// Use the same resting contour as the status item, directly on the surface.
/// AppKit applies its icon tile treatment when NSAlert uses the bundle icon.
fn flat_crown() -> Retained<NSImage> {
    use erlkonig_app::crown;
    let points = crown::frame(std::time::Duration::ZERO, None, true, false).points;
    let draw = RcBlock::new(move |_: NSRect| {
        let path = NSBezierPath::bezierPath();
        let point = |p: &crown::Point| NSPoint::new(p.x * 2.0, p.y * 2.0);
        path.moveToPoint(point(&points[0]));
        for p in &points[1..] {
            path.lineToPoint(point(p));
        }
        path.closePath();
        NSColor::labelColor().setFill();
        path.fill();
        objc2::runtime::Bool::YES
    });
    NSImage::imageWithSize_flipped_drawingHandler(
        NSSize::new(crown::WIDTH * 2.0, crown::HEIGHT * 2.0), true, &draw,
    )
}

/// One band of Lissajous's page-margin réseau. Its half-module arms are 6pt
/// and its horizontal pitch is two (51pt column + 12pt gutter) units.
fn reseau_band(mtm: MainThreadMarker) -> Retained<NSImageView> {
    let draw = RcBlock::new(|_: NSRect| {
        let path = NSBezierPath::bezierPath();
        let mut x = 63.0;
        while x < WIDTH {
            path.moveToPoint(NSPoint::new(x - 6.0, 8.0));
            path.lineToPoint(NSPoint::new(x + 6.0, 8.0));
            path.moveToPoint(NSPoint::new(x, 2.0));
            path.lineToPoint(NSPoint::new(x, 14.0));
            x += 126.0;
        }
        NSColor::labelColor().colorWithAlphaComponent(0.28).setStroke();
        path.setLineWidth(1.0);
        path.stroke();
        objc2::runtime::Bool::YES
    });
    let image = NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(WIDTH, 16.0), false, &draw);
    NSImageView::imageViewWithImage(&image, mtm)
}

pub(crate) fn show(
    mtm: MainThreadMarker,
    form: Form<'_>,
    cancelled: impl Fn() -> bool + 'static,
    terminate: &Arc<AtomicBool>,
) -> Option<Vec<Value>> {
    if cancelled() || terminate.load(Ordering::Relaxed) {
        return None;
    }
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let _editing = crate::protected_access::EditingMenu::install(mtm);
    let alert = NSAlert::new(mtm);
    unsafe { alert.setIcon(Some(&flat_crown())); }
    alert.setMessageText(&NSString::from_str(form.title));
    alert.setInformativeText(&NSString::from_str(form.purpose));
    let save = alert.addButtonWithTitle(&NSString::from_str("Save"));
    let cancel = alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    cancel.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    let height = (form.fields.len() as f64 * ROW_HEIGHT).clamp(ROW_HEIGHT, 340.0);
    let accessory = NSView::initWithFrame(
        NSView::alloc(mtm),
        rect(0.0, 0.0, WIDTH + 20.0, height + 104.0),
    );
    let band = reseau_band(mtm);
    band.setFrame(rect(0.0, height + 84.0, WIDTH, 16.0));
    accessory.addSubview(&band);
    let scroll = NSScrollView::initWithFrame(
        NSScrollView::alloc(mtm),
        rect(0.0, 80.0, WIDTH + 20.0, height),
    );
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDrawsBackground(false);
    let document: Retained<FormDocument> = unsafe {
        msg_send![FormDocument::alloc(mtm), initWithFrame: rect(0.0, 0.0, WIDTH, height)]
    };
    scroll.setDocumentView(Some(&document));
    accessory.addSubview(&scroll);
    let destination = NSTextField::labelWithString(&NSString::from_str(form.destination), mtm);
    destination.setFrame(rect(0.0, 8.0, WIDTH, 20.0));
    destination.setToolTip(Some(&NSString::from_str(form.destination_detail)));
    destination.setFont(Some(&NSFont::systemFontOfSize(
        NSFont::smallSystemFontSize(),
    )));
    destination.setTextColor(Some(&NSColor::secondaryLabelColor()));
    accessory.addSubview(&destination);
    let error = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    error.setFrame(rect(125.0, 42.0, WIDTH - 125.0, 22.0));
    error.setTextColor(Some(&NSColor::systemRedColor()));
    accessory.addSubview(&error);
    let add = unsafe {
        NSButton::buttonWithTitle_target_action(&NSString::from_str("Add field"), None, None, mtm)
    };
    add.setBordered(false);
    add.setAlignment(objc2_app_kit::NSTextAlignment::Left);
    add.setContentTintColor(Some(&NSColor::controlAccentColor()));
    if let Some(plus) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("plus"), None,
    ) {
        add.setImage(Some(&plus));
        add.setImagePosition(objc2_app_kit::NSCellImagePosition::ImageLeading);
    }
    add.setFrame(rect(0.0, 38.0, 112.0, 28.0));
    add.setHidden(!form.allow_add);
    accessory.addSubview(&add);
    let this = FormController::alloc(mtm).set_ivars(FormState {
        rows: RefCell::new(Vec::new()),
        document: document.into_super(),
        error,
        add,
        save,
        cancel,
    });
    let controller: Retained<FormController> = unsafe { msg_send![super(this), init] };
    unsafe {
        controller.ivars().add.setTarget(Some(&controller));
        controller.ivars().add.setAction(Some(sel!(addField:)));
        controller.ivars().save.setTarget(Some(&controller));
        controller.ivars().save.setAction(Some(sel!(saveEntry:)));
    }
    for field in form.fields {
        let row = controller.make_row(field, false);
        controller.ivars().rows.borrow_mut().push(row);
    }
    controller.relayout();
    alert.setAccessoryView(Some(&accessory));
    let window = alert.window();
    if let Some(row) = controller.ivars().rows.borrow().first() {
        window.setInitialFirstResponder(Some(&row.input));
    }
    let cancelled = Arc::new(cancelled);
    let check = cancelled.clone();
    let stopping = terminate.clone();
    let callback = RcBlock::new(move |_: std::ptr::NonNull<NSTimer>| {
        if check() || stopping.load(Ordering::Relaxed) {
            if let Some(mtm) = MainThreadMarker::new() {
                NSApplication::sharedApplication(mtm).abortModal();
            }
        }
    });
    let timer = unsafe { NSTimer::timerWithTimeInterval_repeats_block(0.1, true, &callback) };
    unsafe {
        NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSModalPanelRunLoopMode);
    }
    let response = alert.runModal();
    timer.invalidate();
    // Commit the active field editor before taking values, then end its lifetime.
    window.makeFirstResponder(None);
    let values = (response == NSAlertFirstButtonReturn
        && !cancelled()
        && !terminate.load(Ordering::Relaxed))
    .then(|| {
        controller
            .ivars()
            .rows
            .borrow()
            .iter()
            .map(|row| Value {
                name: Zeroizing::new(row.name.stringValue().to_string()),
                concealed: row.concealed,
                value: Zeroizing::new(row.input.stringValue().to_string()),
            })
            .collect()
    });
    controller.ivars().rows.borrow_mut().clear();
    window.orderOut(None);
    // AppKit/field-editor copies are not guaranteed erased by clearing controls.
    values
}

pub(crate) fn enter(
    mtm: MainThreadMarker,
    prompt: &erlkonig_core::secret_entry::SecretPrompt,
    terminate: &Arc<AtomicBool>,
) -> erlkonig_core::secret_entry::EntryAnswer {
    use erlkonig_core::secret_entry::{EntryAnswer, EntryKind, EntryValue};
    let request = &prompt.request;
    if let Some(form) = &request.form {
        use erlkonig_core::secret_entry::FieldKind;
        use erlkonig_core::secret_entry::{AddedValue, FormValue, RequestedValue};
        if request.protected
            || form.declined
            || !form.fulfilled_by.is_empty()
            || form.fields.is_empty()
            || form.fields.iter().any(|field| field.kind.is_none())
        {
            return EntryAnswer::Cancelled;
        }
        let fields = form
            .fields
            .iter()
            .map(|field| Field {
                name: crate::protected_access::bounded_label(&field.name),
                kind: match field.kind.expect("known requested kind") {
                    FieldKind::Username => "Username",
                    FieldKind::Password => "Password",
                    FieldKind::Url => "URL",
                    FieldKind::Notes => "Notes",
                    FieldKind::CustomText => "Text",
                    FieldKind::CustomSecret => "Secret",
                }
                .into(),
                concealed: field.concealed,
                required: field.required,
            })
            .collect();
        let title = crate::protected_access::bounded_label(&form.label);
        let purpose = crate::protected_access::bounded_label(&form.reason);
        let destination = format!(
            "{} · Encrypted vault",
            crate::protected_access::bounded_label(&request.workspace_label)
        );
        let detail = format!(
            "Workspace: {}\nSecrets: {:?}\nRequest: {:X}\nRequested by: {:X}\nFor: {:X}\nNo sharing grants are created.",
            request.workspace, form.destination, form.id, form.requester, form.recipient
        );
        return match show(
            mtm,
            Form {
                title: &title,
                purpose: &purpose,
                destination: &destination,
                destination_detail: &detail,
                fields,
                allow_add: true,
            },
            prompt.cancellation_check(),
            terminate,
        ) {
            None => EntryAnswer::Cancelled,
            Some(mut values) => {
                let extras = values.split_off(form.fields.len());
                let requested = form
                    .fields
                    .iter()
                    .zip(values)
                    .map(|(field, value)| RequestedValue {
                        field: field.id,
                        value: value.value,
                    })
                    .collect();
                let added = extras
                    .into_iter()
                    .map(|value| AddedValue {
                        name: value.name,
                        kind: if value.concealed {
                            FieldKind::CustomSecret
                        } else {
                            FieldKind::CustomText
                        },
                        value: value.value,
                    })
                    .collect();
                EntryAnswer::SubmitForm(FormValue { requested, added })
            }
        };
    }
    let login = request.kind == EntryKind::Login;
    let mut fields = Vec::new();
    if login {
        fields.push(Field {
            name: "Username or email".into(),
            kind: "Text".into(),
            concealed: false,
            required: true,
        });
    }
    fields.push(Field {
        name: if login { "Password" } else { "Secret value" }.into(),
        kind: "Secret".into(),
        concealed: true,
        required: true,
    });
    let destination = format!(
        "{} · {}",
        crate::protected_access::bounded_label(&request.workspace_label),
        if request.protected {
            "Passphrase protected"
        } else {
            "Encrypted vault"
        }
    );
    let detail = format!(
        "Workspace: {}\nService: {}\nNo sharing grants are created.",
        request.workspace, request.service
    );
    let title = crate::protected_access::bounded_label(&request.name);
    let purpose = format!(
        "Save {} for {}.",
        if login { "a login" } else { "a secret" },
        crate::protected_access::bounded_label(&request.service)
    );
    let answer = match crate::entry_form::show(
        mtm,
        Form {
            title: &title,
            purpose: &purpose,
            destination: &destination,
            destination_detail: &detail,
            fields,
            allow_add: false,
        },
        prompt.cancellation_check(),
        terminate,
    ) {
        Some(values) => {
            let mut values = values.into_iter();
            if login {
                let username = values.next().expect("login username control");
                let password = values.next().expect("login password control");
                EntryAnswer::Submit(EntryValue::login(username.value, password.value))
            } else {
                EntryAnswer::Submit(EntryValue::secret(
                    values.next().expect("secret control").value,
                ))
            }
        }
        None => EntryAnswer::Cancelled,
    };
    if request.protected {
        if let EntryAnswer::Submit(value) = answer {
            let detail = format!(
                "Workspace: {}\nSecret: {}\n\nChoose a strong independent app passphrase, not your Mac login password. Enter it locally for each requested read.\n\nKeep it safely: losing it means losing access. Touch ID recovery is not configured. Cancel saves nothing.",
                crate::protected_access::bounded_label(&request.workspace_label),
                crate::protected_access::bounded_label(&request.name),
            );
            match crate::protected_access::passphrase(
                mtm,
                "Protect a local secret",
                &detail,
                true,
                prompt.cancellation_check(),
                terminate,
            ) {
                Ok(password) => EntryAnswer::Submit(value.with_protection(password)),
                Err(_) => EntryAnswer::Cancelled,
            }
        } else {
            answer
        }
    } else {
        answer
    }
}
