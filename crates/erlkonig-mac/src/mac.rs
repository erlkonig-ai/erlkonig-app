//! macOS shell: AppKit alerts, Login Items, LaunchServices and the status-bar
//! crown, around the shared application in `erlkonig_app::app`.

use crate::crown_display::DisplayCrown;
use crate::login_menu::LoginMenu;
use erlkonig_app::app::{App, Login, Shell};
use erlkonig_app::crown::WorkActivity;
use erlkonig_core::paths::{self, Layout};
use erlkonig_core::secret_entry::{EntryAnswer, SecretPrompt};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSApplication, NSScreen, NSWorkspace};
use objc2_foundation::{NSBundle, NSSize, NSString, NSURL};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tray_icon::menu::MenuEvent;
use tray_icon::{TrayIcon, TrayIconBuilder};
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
use winit::window::WindowId;

enum UserEvent {
    Menu(MenuEvent),
    FacultiesWake,
}

struct MacShell {
    mtm: MainThreadMarker,
    tray: Option<TrayIcon>,
    login_menu: Option<objc2::rc::Retained<LoginMenu>>,
    crown: Option<DisplayCrown>,
    wake_proxy: EventLoopProxy<UserEvent>,
}

fn login() -> objc2::rc::Retained<SMAppService> {
    unsafe { SMAppService::mainAppService() }
}

fn login_status() -> Login {
    match unsafe { login().status() } {
        SMAppServiceStatus::Enabled => Login::On,
        SMAppServiceStatus::RequiresApproval => Login::NeedsApproval,
        _ => Login::Off,
    }
}

/// Public LaunchServices lookup, not a running-process test. Reading bundle
/// metadata does not launch/load its executable or imply account entitlement.
fn installed_app(bundle_id: &str, fallback_name: &str) -> Option<(PathBuf, String)> {
    let url = NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))?;
    let path = PathBuf::from(url.path()?.to_string());
    if !path.is_absolute() || !path.is_dir() {
        return None; // LaunchServices can retain an entry after an app is removed.
    }
    let bundle = NSBundle::bundleWithURL(&url)?;
    let name = ["CFBundleDisplayName", "CFBundleName"]
        .into_iter()
        .find_map(|key| {
            bundle
                .objectForInfoDictionaryKey(&NSString::from_str(key))?
                .downcast::<NSString>()
                .ok()
                .map(|name| name.to_string())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| fallback_name.to_owned());
    Some((path, name))
}

impl Shell for MacShell {
    fn faculties_wake(&self) -> Box<dyn Fn() + Send + Sync> {
        let proxy = self.wake_proxy.clone();
        Box::new(move || { let _ = proxy.send_event(UserEvent::FacultiesWake); })
    }
    fn alert(&mut self, title: &str, text: &str, buttons: &[&str]) -> Option<usize> {
        let app = NSApplication::sharedApplication(self.mtm);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        let visible_size = NSScreen::mainScreen(self.mtm)
            .map(|screen| screen.visibleFrame().size)
            .unwrap_or(NSSize::new(1024.0, 768.0));
        let alert = crate::alert::message_alert(self.mtm, title, text, buttons, visible_size);
        Some((alert.runModal() - NSAlertFirstButtonReturn).max(0) as usize)
    }

    fn startup_alert(&mut self, title: &str, text: &str, buttons: &[&str], terminate: &Arc<AtomicBool>) -> Option<usize> {
        use block2::RcBlock;
        use objc2_app_kit::NSModalPanelRunLoopMode;
        use objc2_foundation::{NSRunLoop, NSTimer};

        let stopping = terminate.clone();
        let check = RcBlock::new(move |_timer: std::ptr::NonNull<NSTimer>| {
            if stopping.load(Ordering::Relaxed) {
                if let Some(mtm) = MainThreadMarker::new() {
                    NSApplication::sharedApplication(mtm).abortModal();
                }
            }
        });
        let timer = unsafe { NSTimer::timerWithTimeInterval_repeats_block(0.1, true, &check) };
        unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSModalPanelRunLoopMode); }
        let answer = self.alert(title, text, buttons);
        timer.invalidate();
        if terminate.load(Ordering::Relaxed) { Some(1) } else { answer }
    }

    fn open_url(&self, url: &str) {
        if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
            NSWorkspace::sharedWorkspace().openURL(&url);
        }
    }

    fn reveal(&self, path: &Path) {
        NSWorkspace::sharedWorkspace().selectFile_inFileViewerRootedAtPath(
            Some(&NSString::from_str(&path.to_string_lossy())),
            &NSString::from_str(""),
        );
    }

    fn show_folder(&self, folder: &Path) -> Result<(), &'static str> {
        if NSWorkspace::sharedWorkspace().selectFile_inFileViewerRootedAtPath(
            None,
            &NSString::from_str(&folder.to_string_lossy()),
        ) {
            Ok(())
        } else {
            Err("Finder could not open the active storage folder.")
        }
    }

    fn login(&self) -> Login {
        login_status()
    }

    fn displayed_login(&self) -> Login {
        self.login_menu.as_ref().map_or(Login::Off, |menu| menu.status())
    }

    fn set_login(&self, on: bool) -> Result<(), String> {
        let service = login();
        let result = unsafe {
            if on {
                service.registerAndReturnError()
            } else {
                service.unregisterAndReturnError()
            }
        };
        result.map_err(|error| error.localizedDescription().to_string())
    }

    fn open_login_settings(&self) {
        unsafe { SMAppService::openSystemSettingsLoginItems() };
    }

    fn detect_apps(&self) -> (Option<(PathBuf, String)>, bool) {
        (
            installed_app("com.openai.codex", "OpenAI"),
            installed_app("com.anthropic.claudefordesktop", "Claude").is_some(),
        )
    }

    fn crown(&mut self, activity: Option<WorkActivity>, needs_attention: bool) {
        if let Some(crown) = &self.crown {
            crown.update(activity, needs_attention);
        }
    }

    fn stop_crown(&mut self) {
        self.crown.take();
    }

    fn show_window(&mut self) {}

    fn unlock_secret(
        &mut self,
        prompt: &erlkonig_core::protected_access::ProtectedPrompt,
        terminate: &Arc<AtomicBool>,
    ) -> erlkonig_core::protected_access::AccessResult {
        crate::protected_access::unlock(self.mtm, prompt, terminate)
    }

    fn enter_secret(&mut self, prompt: &SecretPrompt, terminate: &Arc<AtomicBool>) -> EntryAnswer {
        crate::entry_form::enter(self.mtm, prompt, terminate)
    }

    fn import_1password(
        &mut self,
        prompt: &erlkonig_core::local_import::ImportPrompt,
        terminate: &Arc<AtomicBool>,
    ) -> erlkonig_core::local_import::ImportAnswer {
        crate::local_import::import(self.mtm, prompt, terminate)
    }
}

/// The shared application as this binary's own type: winit's
/// `ApplicationHandler` and `App` both live in other crates, so the orphan
/// rule needs a local type to implement one for the other.
struct Mac(App<MacShell>);

impl ApplicationHandler<UserEvent> for Mac {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause == StartCause::Init {
            let menu = self.0.native_menu();
            self.0.shell.login_menu = Some(LoginMenu::install(
                &menu, self.0.native_login_item(), login_status, self.0.shell.mtm,
            ));
            match TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_autosave_name("ai.erlkonig.app.status")
                .build()
            {
                Ok(tray) => {
                    let mtm = self.0.shell.mtm;
                    if let Some(button) = tray.ns_status_item().and_then(|item| item.button(mtm)) {
                        self.0.shell.crown = Some(DisplayCrown::new(button, self.0.origin(), mtm));
                    } else {
                        self.0.problem = Some("Cannot create crown display".into());
                    }
                    // tray-icon also fits its click-target view when setting
                    // the tooltip. Do this after installing our native image,
                    // so its hit area includes the full, wider crown.
                    let _ = tray.set_tooltip(Some("Erlkonig"));
                    self.0.shell.tray = Some(tray);
                }
                Err(error) => self.0.problem = Some(format!("Cannot create menu: {error}")),
            }
            self.0.start();
        }
        self.0.refresh(event_loop);
    }
    fn resumed(&mut self, _: &ActiveEventLoop) {}
    fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        self.0.faculties_window_event(id, &event);
    }
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Menu(event) => self.0.on_menu(event),
            UserEvent::FacultiesWake => {} // next_wake reads the pending deadline on this thread.
        }
        self.0.refresh(event_loop);
    }
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.0.next_wake()));
    }
    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.0.finish_termination();
    }
}

pub fn main() {
    let mtm = MainThreadMarker::new().expect("Erlkonig starts on the main thread");
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .with_activation_policy(ActivationPolicy::Accessory)
        .build()
        .expect("event loop");
    let terminate = Arc::new(AtomicBool::new(false));
    let modal_terminate = terminate.clone();
    let proxy = event_loop.create_proxy();
    let wake_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        // Native menu callbacks may arrive inside NSAlert's nested loop before
        // winit can dispatch its event. Let the modal's timer observe Quit too.
        if e.id == "erlkonig.quit" {
            modal_terminate.store(true, Ordering::Relaxed);
        }
        let _ = proxy.send_event(UserEvent::Menu(e));
    }));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, terminate.clone()).expect("shutdown signal");
    }
    let shell = MacShell {
        mtm,
        tray: None,
        login_menu: None,
        crown: None,
        wake_proxy,
    };
    let layout = Layout::application(paths::default_data_dir().expect("data directory"))
        .expect("node bootstrap location");
    let mut mac = Mac(App::new(shell, layout, terminate));
    if let Err(error) = event_loop.run_app(&mut mac) {
        eprintln!("Erlkonig: {error}");
    }
    // Idempotent fallback for event-loop construction/execution errors.
    mac.0.finish_termination();
}
