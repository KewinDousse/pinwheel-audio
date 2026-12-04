//! The background process: a hidden top-level window that receives the
//! tray, shortcut, hook, power and session messages.
//!
//! A hidden top-level window rather than a message-only one: message-only
//! windows miss broadcasts such as `TaskbarCreated`.
//!
//! All state lives in [`App`] on the main thread. The window procedure
//! borrows it with `try_borrow_mut`, since some Win32 calls dispatch
//! messages re-entrantly (the tray menu runs its own modal loop).

use crate::audio::Audio;
use crate::hook::{self, HookThread, Notches};
use crate::hotkeys::{Hotkeys, Slot};
use crate::ipc::{
    self, InstanceLock, WM_CAPTURE_BEGIN, WM_CAPTURE_END, WM_OPEN_SETTINGS, WM_PREVIEW_OSD, WM_RELOAD, WM_TOGGLE_MUTE,
    WM_TRAY, WM_UPDATE_CHECKED, WM_VOLUME_NOTCHES,
};
use crate::osd::Osd;
use crate::tray::{self, MenuCommand, Tray};
use crate::{icon, language, logging, paths, shell, start_menu, startup, update};
use pinwheel_core::devices::{DeviceInfo, Resolution, next_output, resolve};
use pinwheel_core::i18n::{Lang, Texts};
use pinwheel_core::osd::Content;
use pinwheel_core::settings::{self, FINE_STEP, LoadIssue, Settings};
use pinwheel_core::status::{self, Status};
use pinwheel_core::update::Release;
use std::cell::RefCell;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    KillTimer, MSG, PBT_APMRESUMEAUTOMATIC, PostQuitMessage, RegisterClassExW, SetTimer, TranslateMessage,
    WINDOW_EX_STYLE, WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP, WM_POWERBROADCAST, WM_RBUTTONUP, WM_TIMER,
    WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_OVERLAPPED, WTS_SESSION_UNLOCK,
};
use windows::core::w;

const TIMER_HOTKEY_RETRY: usize = 20;
const TIMER_TRAY_RETRY: usize = 21;
const TIMER_CAPTURE_END: usize = 22;
const TIMER_UPDATE_CHECK: usize = 23;
const TIMER_UPDATE_RETRY: usize = 24;
const HOTKEY_RETRY_MS: u32 = 30_000;
const UPDATE_CHECK_MS: u32 = 24 * 60 * 60 * 1000;
/// At sign-in, the network is often not ready yet.
const UPDATE_RETRY_MS: u32 = 15 * 60 * 1000;
const TRAY_RETRY_MS: u32 = 2_000;
/// Longer than a capture lasts: the shortcuts come back even if the settings
/// window closes without saying so.
const CAPTURE_MAX_MS: u32 = 20_000;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static TASKBAR_CREATED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct App {
    hwnd: HWND,
    settings: Settings,
    /// Created on first use and dropped after a failure, so a slow audio
    /// service at sign-in or a restart of it is recovered from.
    audio: Option<Audio>,
    hotkeys: Hotkeys,
    osd: Option<Osd>,
    tray: Tray,
    /// `None` when the thread could not start: shortcuts still work.
    hook: Option<HookThread>,
    /// What the status file holds.
    status: Status,
}

/// Runs the background process until "Quit".
pub fn run() {
    let Some(_lock) = InstanceLock::acquire(ipc::MAIN_MUTEX) else {
        // Launching it again opens the settings of the running instance. This
        // process was started by the user, so it can pass on the right to
        // come to the front, which the background process lacks.
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        ipc::notify_main(WM_OPEN_SETTINGS);
        return;
    };
    logging::init("main", true);
    unsafe {
        // The manifest already asks for it; this covers a missing manifest.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let hwnd = match create_main_window() {
        Ok(hwnd) => hwnd,
        Err(e) => {
            log::error!("creating the main window failed: {e}");
            return;
        }
    };
    TASKBAR_CREATED.set(Tray::taskbar_created_message());
    let _ = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) };

    let settings_path = paths::settings_file();
    let first_run = !settings_path.exists();
    let (settings, issue) = settings::load(&settings_path);
    // The file marks that the first run happened, even if the user changes
    // nothing in the settings window.
    if first_run && let Err(e) = settings::save(&settings_path, &settings) {
        log::error!("writing the default settings failed: {e}");
    }

    let osd = Osd::new(hwnd)
        .inspect_err(|e| log::error!("creating the display failed: {e}"))
        .ok();
    let mut app = App {
        hwnd,
        settings,
        audio: None,
        hotkeys: Hotkeys::default(),
        osd,
        tray: Tray::new(hwnd),
        hook: HookThread::start(hwnd)
            .inspect_err(|e| log::error!("starting the wheel hook failed: {e}"))
            .ok(),
        status: Status::default(),
    };
    app.report_load_issue(issue);
    app.apply_settings();
    if app.settings.check_updates {
        update::start(hwnd);
    }
    unsafe { SetTimer(Some(hwnd), TIMER_UPDATE_CHECK, UPDATE_CHECK_MS, None) };
    if !app.tray.show() {
        log::warn!("the notification area is not ready, retrying");
        unsafe { SetTimer(Some(hwnd), TIMER_TRAY_RETRY, TRAY_RETRY_MS, None) };
    }
    startup::refresh_path();
    start_menu::refresh();
    APP.set(Some(app));

    if first_run {
        open_settings();
    } else {
        // Without the settings window, this is the only sign that it started.
        with_app(|app| {
            let text = app.texts().started.into();
            app.show(&Content::Started {
                text,
                icons: icon::images(),
            });
        });
    }

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    // Drops the tray icon and stops the hook thread.
    APP.set(None);
    log::info!("Pinwheel stopped");
}

fn create_main_window() -> windows::core::Result<HWND> {
    let instance = unsafe { GetModuleHandleW(None) }?.into();
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: ipc::MAIN_CLASS,
        ..Default::default()
    };
    unsafe { RegisterClassExW(&wc) };
    // Never shown.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            ipc::MAIN_CLASS,
            w!("Pinwheel"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

fn open_settings() {
    let Ok(exe) = std::env::current_exe() else { return };
    // Lets the new process bring its window to the front.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    if let Err(e) = std::process::Command::new(exe).arg(ipc::SETTINGS_ARG).spawn() {
        log::error!("opening the settings failed: {e}");
    }
}

impl App {
    fn with_audio<T>(&mut self, action: impl Fn(&Audio) -> windows::core::Result<T>) -> Option<T> {
        // One retry with a fresh enumerator covers a restarted audio service.
        for attempt in 0..2 {
            if self.audio.is_none() {
                self.audio = Audio::new().inspect_err(|e| log::warn!("audio unavailable: {e}")).ok();
            }
            let audio = self.audio.as_ref()?;
            match action(audio) {
                Ok(value) => return Some(value),
                Err(e) => {
                    log::warn!("audio call failed (attempt {}): {e}", attempt + 1);
                    self.audio = None;
                }
            }
        }
        None
    }

    fn lang(&self) -> Lang {
        language::current(&self.settings)
    }

    fn texts(&self) -> &'static Texts {
        self.lang().texts()
    }

    fn show(&mut self, content: &Content) {
        let (style, lang) = (self.settings.osd, self.lang());
        if let Some(osd) = self.osd.as_mut() {
            osd.show(content, style, lang);
        }
    }

    fn on_volume_notches(&mut self, notches: Notches) {
        let mut shown = None;
        for (count, step) in [(notches.normal, self.settings.volume_step), (notches.fine, FINE_STEP)] {
            if count != 0 {
                shown = self.with_audio(|audio| audio.change_volume(count, step)).or(shown);
            }
        }
        if let Some(volume) = shown {
            self.show(&Content::Volume(volume));
        }
    }

    fn on_toggle_mute(&mut self) {
        if let Some(volume) = self.with_audio(Audio::toggle_mute) {
            log::info!("muted: {}", volume.muted);
            self.show(&Content::Volume(volume));
        }
    }

    fn on_hotkey(&mut self, slot: Slot) {
        match slot {
            Slot::Output(index) => match self.settings.outputs.get(index) {
                Some(binding) => log::info!("shortcut pressed for \"{}\"", binding.name),
                None => return,
            },
            Slot::NextOutput => log::info!("next output shortcut pressed"),
        }
        let Some(devices) = self.with_audio(Audio::outputs) else {
            return;
        };
        let index = match slot {
            Slot::Output(index) => index,
            Slot::NextOutput => {
                let default_id = self.with_audio(Audio::default_output_id);
                match next_output(&self.settings.outputs, &devices, default_id.as_deref()) {
                    Some(index) => index,
                    None => {
                        self.show(&Content::Notice(self.texts().no_listed_output_connected.into()));
                        return;
                    }
                }
            }
        };
        self.switch_to(index, &devices);
    }

    fn switch_to(&mut self, index: usize, devices: &[DeviceInfo]) {
        let binding = self.settings.outputs[index].clone();
        let target = match resolve(&binding.id, &binding.name, devices) {
            Resolution::Ready(device) => device.clone(),
            Resolution::Moved(device) => {
                log::info!(
                    "\"{}\" has a new ID ({} -> {}), updating the settings",
                    binding.name,
                    binding.id,
                    device.id
                );
                let device = device.clone();
                self.rebind(index, &device.id, &device.name);
                device
            }
            Resolution::Unavailable(_) | Resolution::Unknown => {
                self.show(&Content::Notice((self.texts().output_disconnected)(&binding.name)));
                return;
            }
        };

        let switched = self.with_audio(|audio| audio.set_default(&target.id, binding.communications));
        // A silent failure of the undocumented API would show up here.
        let now = self.with_audio(Audio::default_output_id);
        if switched.is_some() && now.as_deref() == Some(target.id.as_str()) {
            log::info!("default output: {}", target.name);
            self.show(&Content::Output(target.name));
        } else {
            log::error!("switching to \"{}\" failed (default is now {now:?})", target.name);
            self.show(&Content::Notice((self.texts().output_switch_failed)(&target.name)));
        }
    }

    /// Saves the new ID of a moved output. This is the only write the
    /// background process makes to the settings, and it follows a key press.
    fn rebind(&mut self, index: usize, id: &str, name: &str) {
        let output = &mut self.settings.outputs[index];
        output.id = id.to_owned();
        output.name = name.to_owned();
        if let Err(e) = settings::save(&paths::settings_file(), &self.settings) {
            log::error!("saving the settings failed: {e}");
        }
        self.register_hotkeys();
    }

    fn reload(&mut self) {
        match settings::load(&paths::settings_file()) {
            // A failed read keeps the shortcuts that are registered.
            (_, Some(LoadIssue::Io(e))) => log::error!("reading the settings failed, keeping the current ones: {e}"),
            (settings, issue) => {
                let checked_before = self.settings.check_updates;
                self.settings = settings;
                self.report_load_issue(issue);
                self.apply_settings();
                match (checked_before, self.settings.check_updates) {
                    (false, true) => update::start(self.hwnd),
                    (true, false) => self.set_update(None),
                    _ => {}
                }
            }
        }
    }

    fn apply_settings(&mut self) {
        hook::configure(self.settings.fine_step, self.settings.middle_click_mute);
        self.register_hotkeys();
    }

    fn on_update_checked(&mut self) {
        let result = update::take_result();
        match &result {
            Some(Err(update::Failure::Offline(_))) => {
                unsafe { SetTimer(Some(self.hwnd), TIMER_UPDATE_RETRY, UPDATE_RETRY_MS, None) };
            }
            Some(_) => {
                let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_UPDATE_RETRY) };
            }
            None => {}
        }
        match result {
            // Turned off while the check ran.
            Some(_) if !self.settings.check_updates => {}
            Some(Ok(Some(release))) => {
                log::info!("Pinwheel {} is available", release.version);
                self.set_update(Some(release));
            }
            Some(Ok(None)) => {
                log::info!("Pinwheel is up to date");
                self.set_update(None);
            }
            // What was found before still holds.
            Some(Err(e)) => log::warn!("checking for updates failed: {e}"),
            None => {}
        }
    }

    fn set_update(&mut self, release: Option<Release>) {
        if self.status.update != release {
            self.status.update = release;
            self.write_status();
        }
    }

    fn report_load_issue(&mut self, issue: Option<LoadIssue>) {
        match issue {
            None => {}
            Some(LoadIssue::Corrupt { backup, error }) => {
                log::error!("unreadable settings ({error}), kept as {}", backup.display());
                self.show(&Content::Notice(self.texts().settings_corrupt_notice.into()));
            }
            Some(LoadIssue::Io(e)) => log::error!("reading the settings failed: {e}"),
        }
    }

    fn suspend_hotkeys(&mut self) {
        self.hotkeys.suspend(self.hwnd);
        unsafe { SetTimer(Some(self.hwnd), TIMER_CAPTURE_END, CAPTURE_MAX_MS, None) };
    }

    fn resume_hotkeys(&mut self) {
        let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_CAPTURE_END) };
        self.register_hotkeys();
    }

    fn register_hotkeys(&mut self) {
        let refusals = self.hotkeys.register_all(self.hwnd, &self.settings);
        self.set_refusals(refusals);
        if self.hotkeys.has_refused() {
            unsafe { SetTimer(Some(self.hwnd), TIMER_HOTKEY_RETRY, HOTKEY_RETRY_MS, None) };
        }
    }

    fn set_refusals(&mut self, refusals: Status) {
        self.status.hotkey_errors = refusals.hotkey_errors;
        self.status.next_output_error = refusals.next_output_error;
        self.write_status();
    }

    fn write_status(&self) {
        if let Err(e) = status::save(&paths::status_file(), &self.status) {
            log::warn!("writing the status failed: {e}");
        }
    }

    fn on_timer(&mut self, id: usize) {
        if self.osd.as_mut().is_some_and(|osd| osd.on_timer(id)) {
            return;
        }
        match id {
            TIMER_HOTKEY_RETRY => {
                if let Some(refusals) = self.hotkeys.retry_refused(self.hwnd, &self.settings) {
                    self.set_refusals(refusals);
                }
                if !self.hotkeys.has_refused() {
                    let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_HOTKEY_RETRY) };
                }
            }
            TIMER_CAPTURE_END => self.resume_hotkeys(),
            TIMER_UPDATE_CHECK if self.settings.check_updates => update::start(self.hwnd),
            TIMER_UPDATE_RETRY => {
                let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_UPDATE_RETRY) };
                if self.settings.check_updates {
                    update::start(self.hwnd);
                }
            }
            TIMER_TRAY_RETRY if self.tray.show() => {
                let _ = unsafe { KillTimer(Some(self.hwnd), TIMER_TRAY_RETRY) };
            }
            _ => {}
        }
    }

    fn reinstall_hook(&mut self) {
        if let Some(hook) = &self.hook {
            hook.reinstall();
        }
    }

    /// The settings window saves, and so sends `WM_RELOAD`, before asking.
    fn preview(&mut self) {
        if let Some(volume) = self.with_audio(Audio::volume) {
            self.show(&Content::Volume(volume));
        }
    }
}

/// Runs `action` on the app unless it is already borrowed further up the
/// stack (re-entrant dispatch), in which case the message is dropped.
fn with_app(action: impl FnOnce(&mut App)) {
    APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut guard) => {
            if let Some(app) = guard.as_mut() {
                action(app);
            }
        }
        Err(_) => log::warn!("message dropped: app busy"),
    });
}

/// The tray menu reads the language and the update without holding the
/// app borrow through its modal loop.
fn menu_state() -> (Lang, Option<Release>) {
    APP.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|app| app.as_ref().map(|app| (app.lang(), app.status.update.clone())))
            .unwrap_or((Lang::English, None))
    })
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_VOLUME_NOTCHES => {
            // Read even when the app is busy, or the hook would wait for this message forever.
            let notches = hook::take_notches();
            if notches.normal != 0 || notches.fine != 0 {
                with_app(|app| app.on_volume_notches(notches));
            }
        }
        WM_TOGGLE_MUTE => with_app(App::on_toggle_mute),
        WM_HOTKEY => {
            if let Some(slot) = Slot::from_id(wparam.0) {
                with_app(|app| app.on_hotkey(slot));
            }
        }
        WM_TRAY => match lparam.0 as u32 {
            WM_LBUTTONUP => open_settings(),
            WM_RBUTTONUP => {
                let (lang, update) = menu_state();
                match tray::show_menu(hwnd, lang, update.as_ref()) {
                    Some(MenuCommand::Settings) => open_settings(),
                    Some(MenuCommand::Update) => {
                        if let Some(release) = update {
                            shell::open(&release.url);
                        }
                    }
                    Some(MenuCommand::Quit) => {
                        let _ = unsafe { DestroyWindow(hwnd) };
                    }
                    None => {}
                }
            }
            _ => {}
        },
        WM_UPDATE_CHECKED => with_app(App::on_update_checked),
        WM_OPEN_SETTINGS => open_settings(),
        WM_RELOAD => with_app(App::reload),
        WM_PREVIEW_OSD => with_app(App::preview),
        WM_CAPTURE_BEGIN => with_app(App::suspend_hotkeys),
        WM_CAPTURE_END => with_app(App::resume_hotkeys),
        WM_TIMER => with_app(|app| app.on_timer(wparam.0)),
        WM_POWERBROADCAST if wparam.0 as u32 == PBT_APMRESUMEAUTOMATIC => with_app(App::reinstall_hook),
        WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_SESSION_UNLOCK => with_app(App::reinstall_hook),
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ if msg != 0 && msg == TASKBAR_CREATED.get() => with_app(|app| {
            app.tray.hide();
            app.tray.show();
        }),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}
