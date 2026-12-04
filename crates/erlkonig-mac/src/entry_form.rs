//! Native local entry. Only the returned zeroizing buffers leave this modal;
//! no clipboard reads, logging, storage handles or grants belong to this view.

use block2::RcBlock;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, sel,
};
use objc2_app_kit::{
    NSPanel, NSBackingStoreType, NSWindowStyleMask, NSWindowTitleVisibility, NSModalResponseOK, NSEvent, NSEventType, NSEventModifierFlags, NSTextView, NSTextInputClient, NSApplication, NSBezierPath, NSButton, NSColor, NSFont, NSImage,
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

const WIDTH: f64 = 680.0;
const PAD: f64 = 40.0;
const ROW_HEIGHT: f64 = 54.0;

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
    page: Retained<NSView>,
    title: Retained<NSTextField>,
    purpose: Retained<NSTextField>,
    destination: Retained<NSTextField>,
    visible_height: f64,
    field_width: f64,
    error: Retained<NSTextField>,
    add: Retained<NSButton>,
    save: Retained<NSButton>,
    cancel: Retained<NSButton>,
}

define_class!(
    #[unsafe(super = NSPanel)]
    #[thread_kind = MainThreadOnly]
    struct EntryPanel;
    unsafe impl NSObjectProtocol for EntryPanel {}
    impl EntryPanel {
        #[unsafe(method(sendEvent:))]
        fn send_event(&self, event: &NSEvent) {
            if event.r#type() == NSEventType::KeyDown && matches!(event.keyCode(), 36 | 48 | 53 | 76) {
                let flags = event.modifierFlags();
                if !flags.intersects(NSEventModifierFlags::Command | NSEventModifierFlags::Control | NSEventModifierFlags::Option) {
                    let responder = self.firstResponder();
                    let editor = responder.as_deref().and_then(|r| r.downcast_ref::<NSTextView>());
                    if !editor.is_some_and(|e| e.hasMarkedText()) {
                        match event.keyCode() {
                            36 | 76 => {
                                // Return activates a focused button only. In text
                                // fields the editor keeps its normal commit behavior.
                                if let Some(button) = responder.as_deref().and_then(|r| r.downcast_ref::<NSButton>()) {
                                    unsafe { button.performClick(None); }
                                    return;
                                }
                            }
                            53 => { NSApplication::sharedApplication(self.mtm()).abortModal(); return; }
                            48 => {
                                // A field editor is shared. Its delegate identifies the
                                // actual text field in this form's explicit key loop.
                                let origin = editor.filter(|e| e.isFieldEditor())
                                    .and_then(|e| e.delegate())
                                    .and_then(|d| d.downcast::<NSView>().ok())
                                    .or_else(|| responder.and_then(|r| r.downcast::<NSView>().ok()));
                                if let Some(view) = origin {
                                    let next = unsafe { if flags.contains(NSEventModifierFlags::Shift) {
                                        view.previousKeyView()
                                    } else { view.nextKeyView() } };
                                    if let Some(next) = next {
                                        if self.makeFirstResponder(Some(&next)) {
                                            if let Some(scroll) = next.enclosingScrollView() {
                                                if let Some(page) = scroll.documentView() {
                                                    let bounds = next.convertRect_toView(next.bounds(), Some(&page));
                                                    page.scrollRectToVisible(rect(bounds.origin.x, bounds.origin.y - 10.0,
                                                        bounds.size.width, bounds.size.height + 24.0));
                                                }
                                            }
                                            return;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            unsafe { msg_send![super(self), sendEvent: event] }
        }
    }
);

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    struct FormPage;
    unsafe impl NSObjectProtocol for FormPage {}
    impl FormPage {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool { true }
    }
);

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    struct FormDocument;
    unsafe impl NSObjectProtocol for FormDocument {}
    impl FormDocument {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool { true }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty: NSRect) {
            let frame = self.bounds();
            let plate = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(frame, 8.0, 8.0);
            NSColor::controlBackgroundColor().setFill();
            plate.fill();
            NSColor::separatorColor().setFill();
            let mut y = ROW_HEIGHT;
            while y < frame.size.height {
                if y >= dirty.origin.y && y <= dirty.origin.y + dirty.size.height {
                    NSBezierPath::fillRect(rect(12.0, y, frame.size.width - 24.0, 0.5));
                }
                y += ROW_HEIGHT;
            }
        }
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

        #[unsafe(method(cancelEntry:))]
        fn cancel_entry(&self, _: &NSButton) {
            NSApplication::sharedApplication(self.mtm()).abortModal();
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
            NSApplication::sharedApplication(self.mtm()).stopModalWithCode(NSModalResponseOK);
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
        name.setFont(Some(&NSFont::systemFontOfSize(14.0)));
        let input = value_field(mtm, field.concealed);
        input.setFont(Some(&NSFont::systemFontOfSize(14.0)));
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
        let width = self.ivars().field_width;
        let rows = self.ivars().rows.borrow();
        self.ivars()
            .document
            .setFrameSize(NSSize::new(width, rows.len() as f64 * ROW_HEIGHT));
        let state = self.ivars();
        let has_add = !state.add.isHidden();
        let footer_height = state.destination.frame().size.height.max(28.0);
        let footer_gap = if has_add { 52.0 } else { 40.0 };
        let header_height = state.title.frame().size.height + 6.0 + state.purpose.frame().size.height;
        let group_height = header_height + 24.0 + state.document.frame().size.height
            + 12.0 + footer_gap + footer_height;
        let top = ((state.visible_height - group_height) * 0.5).max(PAD);
        state.title.setFrameOrigin(NSPoint::new(PAD - 2.0, top));
        state.purpose.setFrameOrigin(NSPoint::new(PAD - 2.0, top + state.title.frame().size.height + 6.0));
        state.document.setFrameOrigin(NSPoint::new(PAD, top + header_height + 24.0));
        let bottom = state.document.frame().origin.y + state.document.frame().size.height;
        let add_y = bottom + 12.0;
        state.add.setFrame(rect(PAD, add_y, 90.0, 24.0));
        let error_x = if has_add { 98.0 } else { 0.0 };
        state.error.setFrame(rect(PAD + error_x, add_y + 3.0, width - error_x, 18.0));
        let footer_y = add_y + footer_gap;
        state.destination.setFrameOrigin(NSPoint::new(PAD - 2.0, footer_y + (footer_height - state.destination.frame().size.height) * 0.5));
        let button_y = footer_y + (footer_height - 28.0) * 0.5;
        state.cancel.setFrame(rect(PAD + width - 164.0, button_y, 78.0, 28.0));
        state.save.setFrame(rect(PAD + width - 78.0, button_y, 78.0, 28.0));
        state.page.setFrameSize(NSSize::new(width + 2.0 * PAD, (footer_y + footer_height + PAD).max(state.visible_height)));
        let mut keys: Vec<&NSView> = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            let y = i as f64 * ROW_HEIGHT;
            let name_width = (width - 36.0) * 0.36;
            let input_x = name_width + 24.0;
            let action_width = if row.remove.is_some() { 36.0 } else { 0.0 };
            row.name.setFrame(rect(12.0, y + 6.0, name_width, 23.0));
            row.kind.setFrame(rect(12.0, y + 29.0, name_width, 17.0));
            row.input.setFrame(rect(input_x, y + 13.0, width - input_x - 12.0 - action_width, 28.0));
            if let Some(choice) = &row.choice {
                choice.setControlSize(objc2_app_kit::NSControlSize::Small);
                choice.setFrame(rect(12.0, y + 29.0, name_width.min(108.0), 19.0));
                choice.setTag(i as isize);
                keys.push(&row.name);
                keys.push(choice);
            }
            keys.push(&row.input);
            if let Some(remove) = &row.remove {
                remove.setFrame(rect(width - 41.0, y + 15.0, 29.0, 24.0));
                remove.setTag(i as isize);
                keys.push(remove);
            }
        }
        if !self.ivars().add.isHidden() {
            keys.push(&self.ivars().add);
        }
        keys.push(&self.ivars().cancel);
        keys.push(&self.ivars().save);
        for i in 0..keys.len() {
            unsafe {
                keys[i].setNextKeyView(Some(keys[(i + 1) % keys.len()]));
            }
        }
    }
}

fn header_label(text: &str, size: f64, title: bool, mtm: MainThreadMarker) -> Retained<NSTextField> {
    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(text), mtm);
    let font = if title { NSFont::boldSystemFontOfSize(size) } else { NSFont::systemFontOfSize(size) };
    label.setFont(Some(&font));
    if !title { label.setTextColor(Some(&NSColor::secondaryLabelColor())); }
    label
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
    let screen = objc2_app_kit::NSScreen::mainScreen(mtm)
        .map_or(NSSize::new(800.0, 600.0), |screen| screen.visibleFrame().size);
    let width = WIDTH.min((screen.width - 2.0 * PAD - 24.0).max(1.0));
    let title = header_label(form.title, 23.0, true, mtm);
    let purpose = header_label(form.purpose, 14.0, false, mtm);
    let destination = header_label(form.destination, NSFont::smallSystemFontSize(), false, mtm);
    let measure = |label: &NSTextField, width| {
        label.cell().unwrap().cellSizeForBounds(rect(0.0, 0.0, width, 4096.0)).height.ceil()
    };
    let title_h = measure(&title, width);
    let purpose_h = measure(&purpose, width);
    let footer_width = width - 174.0;
    let footer_height = measure(&destination, footer_width);
    let purpose_y = PAD + title_h + 6.0;
    let fields_y = purpose_y + purpose_h + 24.0;
    let content_height = fields_y + form.fields.len() as f64 * ROW_HEIGHT + 12.0
        + if form.allow_add { 56.0 } else { 43.0 } + footer_height.max(28.0) + PAD;
    let visible_height = content_height.max(480.0).min(680.0).min((screen.height - 48.0).max(1.0));
    let frame = rect(0.0, 0.0, width + 2.0 * PAD, visible_height);
    let style = NSWindowStyleMask::Titled | NSWindowStyleMask::FullSizeContentView;
    let window: Retained<EntryPanel> = unsafe {
        msg_send![EntryPanel::alloc(mtm), initWithContentRect: frame, styleMask: style,
            backing: NSBackingStoreType::Buffered, defer: false]
    };
    window.setAutorecalculatesKeyViewLoop(false);
    window.setTitle(&NSString::from_str(form.title));
    window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
    window.setTitlebarAppearsTransparent(true);
    window.setMovableByWindowBackground(true);
    let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
    scroll.setAutomaticallyAdjustsContentInsets(false);
    scroll.setContentInsets(objc2_foundation::NSEdgeInsets { top: 0.0, left: 0.0, bottom: 0.0, right: 0.0 });
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDrawsBackground(false);
    window.setContentView(Some(&scroll));
    let page: Retained<FormPage> = unsafe { msg_send![FormPage::alloc(mtm), initWithFrame: frame] };
    scroll.setDocumentView(Some(&page));
    title.setFrame(rect(PAD - 2.0, PAD, width, title_h));
    purpose.setFrame(rect(PAD - 2.0, purpose_y, width, purpose_h));
    page.addSubview(&title);
    page.addSubview(&purpose);
    let button = |label: &str| unsafe {
        NSButton::buttonWithTitle_target_action(&NSString::from_str(label), None, None, mtm)
    };
    let save = button("Save");
    let cancel = button("Cancel");
    cancel.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    save.setBezelColor(Some(&NSColor::controlAccentColor()));
    page.addSubview(&save);
    page.addSubview(&cancel);
    let document: Retained<FormDocument> = unsafe {
        msg_send![FormDocument::alloc(mtm), initWithFrame: rect(PAD, fields_y, width, 0.0)]
    };
    page.addSubview(&document);
    destination.setFrameSize(NSSize::new(footer_width, footer_height));
    destination.setToolTip(Some(&NSString::from_str(form.destination_detail)));
    page.addSubview(&destination);
    let error = NSTextField::labelWithString(&NSString::from_str(""), mtm);
    error.setTextColor(Some(&NSColor::systemRedColor()));
    page.addSubview(&error);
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
    add.setHidden(!form.allow_add);
    page.addSubview(&add);
    let this = FormController::alloc(mtm).set_ivars(FormState {
        rows: RefCell::new(Vec::new()),
        document: document.into_super(),
        page: page.into_super(),
        title,
        purpose,
        destination,
        visible_height,
        field_width: width,
        error,
        add,
        save,
        cancel,
    });
    let controller: Retained<FormController> = unsafe { msg_send![super(this), init] };
    unsafe {
        controller.ivars().cancel.setTarget(Some(&controller));
        controller.ivars().cancel.setAction(Some(sel!(cancelEntry:)));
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
    window.center();
    window.makeKeyAndOrderFront(None);
    if let Some(row) = controller.ivars().rows.borrow().first() {
        window.setInitialFirstResponder(Some(&row.input));
        window.makeFirstResponder(Some(&row.input));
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
    let response = app.runModalForWindow(&window);
    timer.invalidate();
    // Commit the active field editor before taking values, then end its lifetime.
    window.makeFirstResponder(None);
    let values = (response == NSModalResponseOK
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
