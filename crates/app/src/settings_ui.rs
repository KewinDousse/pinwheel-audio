//! The settings window (process started with `--settings`).
//!
//! Every change is saved right away, then the background process is told to
//! reload. The window polls the device list, the status file and the
//! settings file once a second; the latter can change behind its back when
//! the background process rebinds a moved output.

use crate::audio::Audio;
use crate::ipc::{self, InstanceLock, WM_RELOAD, wide};
use crate::keys::{self, Capture, Captured};
use crate::osd_preview::Preview;
use crate::settings_theme::{self as theme, Icon, Leading, Palette, Themes};
use crate::startup::{self, StartupState};
use crate::{icon, language, paths, shell, window_place};
use eframe::egui::{self, Margin, RichText};
use pinwheel_core::devices::{DeviceInfo, OutputKind, Resolution, resolve};
use pinwheel_core::hotkey::Hotkey;
use pinwheel_core::i18n::{Lang, Texts};
use pinwheel_core::settings::{
    self, OSD_DURATION_MS, OSD_OPACITY, OsdPosition, OsdScreen, OsdStyle, OutputBinding, Settings, duplicate_hotkey,
    next_output_duplicate,
};
use pinwheel_core::status::{self, Status};
use pinwheel_core::volume::{STEP_RANGE, VolumeState};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::{FILETIME, HWND, RECT};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow};
use windows::core::PCWSTR;

const REFRESH_EVERY: Duration = Duration::from_secs(1);
const PAGE_MARGIN: Margin = Margin {
    left: 24,
    right: 24,
    top: 4,
    bottom: 24,
};

pub fn run() {
    let Some(_lock) = InstanceLock::acquire(ipc::SETTINGS_MUTEX) else {
        focus_existing_window();
        return;
    };
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

    let app = SettingsApp::new();
    let title = app.texts().settings_title;
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size([640.0, 600.0])
        .with_min_inner_size([520.0, 420.0]);
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let setup = Box::new(|cc: &eframe::CreationContext| {
        let mut app = app;
        app.themes.install(&cc.egui_ctx);
        // The window stays hidden until its first frame is drawn.
        app.hwnd = window_hwnd(cc);
        // `place` stays empty, so that the first refresh saves the place
        // even of a window never moved: Windows cascades new windows.
        if let Some(hwnd) = app.hwnd {
            window_place::restore(hwnd);
        }
        Ok(Box::new(app) as Box<dyn eframe::App>)
    });
    if let Err(e) = eframe::run_native(title, options, setup) {
        log::error!("the settings window failed: {e}");
    }
}

/// The open window may still have the title of another language.
fn focus_existing_window() {
    for lang in Lang::ALL {
        let title = wide(lang.texts().settings_title);
        if let Ok(hwnd) = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) } {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            return;
        }
    }
}

/// The largest image of the icon, for the title bar and taskbar.
fn window_icon() -> Option<egui::IconData> {
    let pixmap = icon::images().into_iter().max_by_key(tiny_skia::Pixmap::width)?;
    let rgba = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    Some(egui::IconData {
        rgba,
        width: pixmap.width(),
        height: pixmap.height(),
    })
}

/// The smallest image of the icon that stays sharp as a header icon at
/// `pixels_per_point`.
fn logo_texture(ctx: &egui::Context, pixels_per_point: f32) -> Option<egui::TextureHandle> {
    let wanted = (theme::ICON_SIZE * pixels_per_point).ceil() as u32;
    let mut images = icon::images();
    images.sort_by_key(tiny_skia::Pixmap::width);
    let pixmap = images.iter().find(|p| p.width() >= wanted).or(images.last())?;
    let size = [pixmap.width() as usize, pixmap.height() as usize];
    let image = egui::ColorImage::from_rgba_premultiplied(size, pixmap.data());
    Some(ctx.load_texture("logo", image, egui::TextureOptions::LINEAR))
}

struct SettingsApp {
    path: PathBuf,
    settings: Settings,
    /// The settings as last read from or written to the file.
    saved: Settings,
    /// Modification time of the file as last read or written.
    file_time: Option<SystemTime>,
    audio: Option<Audio>,
    devices: Vec<DeviceInfo>,
    status: Status,
    startup: StartupState,
    main_running: bool,
    last_refresh: Option<Instant>,
    error: Option<String>,
    capture: Option<ActiveCapture>,
    /// ID of the Windows default output.
    default_id: Option<String>,
    /// Of the default output, for the display's preview.
    volume: Option<VolumeState>,
    open: Option<Fold>,
    /// The card opened by the pass before: its rows are drawn now, so it
    /// can be scrolled into view.
    reveal: bool,
    /// Language of the window title, updated when the setting changes.
    title_lang: Lang,
    /// The settings window, to keep its place.
    hwnd: Option<HWND>,
    /// The window's normal rectangle as last saved.
    place: Option<RECT>,
    /// The time the window took to show is logged once.
    shown_logged: bool,
    themes: Themes,
    /// Built when the display card first opens.
    preview: Option<Preview>,
    /// The logo of the About card, with the scale it was picked for.
    logo: Option<(f32, egui::TextureHandle)>,
}

/// Shortcut being captured.
struct ActiveCapture {
    target: CaptureTarget,
    capture: Capture,
    started: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureTarget {
    /// The output at this index.
    Output(usize),
    NextOutput,
}

impl ActiveCapture {
    /// The share of the capture's time left, from 1 to 0.
    fn remaining(&self) -> f32 {
        let timeout = Duration::from_millis(u64::from(keys::TIMEOUT_MS));
        1.0 - self.started.elapsed().as_secs_f32() / timeout.as_secs_f32()
    }
}

impl SettingsApp {
    fn new() -> Self {
        let path = paths::settings_file();
        let (settings, issue) = settings::load(&path);
        let lang = language::current(&settings);
        let texts = lang.texts();
        let error = issue.map(|issue| match issue {
            settings::LoadIssue::Corrupt { backup, .. } => (texts.settings_corrupt)(&backup.display().to_string()),
            settings::LoadIssue::Io(e) => (texts.settings_unreadable)(&e.to_string()),
        });
        Self {
            file_time: file_time(&path),
            path,
            saved: settings.clone(),
            settings,
            audio: None,
            devices: Vec::new(),
            status: Status::default(),
            startup: startup::state(),
            main_running: false,
            last_refresh: None,
            error,
            capture: None,
            default_id: None,
            volume: None,
            open: None,
            reveal: false,
            title_lang: lang,
            hwnd: None,
            place: None,
            shown_logged: false,
            themes: Themes::new(),
            preview: None,
            logo: None,
        }
    }

    fn lang(&self) -> Lang {
        language::current(&self.settings)
    }

    fn texts(&self) -> &'static Texts {
        self.lang().texts()
    }

    /// Picked again when the window moves to a screen of another scale.
    fn logo(&mut self, ctx: &egui::Context) -> Option<egui::TextureHandle> {
        let scale = ctx.pixels_per_point();
        if self.logo.as_ref().is_none_or(|(picked_for, _)| *picked_for != scale) {
            self.logo = logo_texture(ctx, scale).map(|texture| (scale, texture));
        }
        self.logo.as_ref().map(|(_, texture)| texture.clone())
    }

    fn start_capture(&mut self, target: CaptureTarget, ctx: &egui::Context) {
        // Dropping a previous capture stops it first.
        self.capture = None;
        // egui also gets the keys: Space or Enter, typed as the shortcut,
        // would press the focused button.
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
        let ctx = ctx.clone();
        match Capture::start(move || ctx.request_repaint()) {
            Ok(capture) => {
                self.capture = Some(ActiveCapture {
                    target,
                    capture,
                    started: Instant::now(),
                })
            }
            Err(e) => {
                log::error!("starting the shortcut capture failed: {e}");
                self.error = Some(self.texts().capture_failed.into());
            }
        }
    }

    /// The capture ends by itself (key pressed, Escape, focus lost, timeout)
    /// and wakes the UI up with its result.
    fn poll_capture(&mut self) {
        let Some(active) = &self.capture else { return };
        let target = active.target;
        let Some(result) = active.capture.poll() else { return };
        self.capture = None;
        match result {
            Captured::Hotkey(hotkey) => match target {
                CaptureTarget::Output(index) => {
                    if let Some(output) = self.settings.outputs.get_mut(index) {
                        output.hotkey = Some(hotkey);
                    }
                }
                CaptureTarget::NextOutput => self.settings.next_output_hotkey = Some(hotkey),
            },
            Captured::Cancelled => {}
            Captured::Failed => self.error = Some(self.texts().capture_failed.into()),
        }
    }

    fn refresh(&mut self) {
        if self.last_refresh.is_some_and(|at| at.elapsed() < REFRESH_EVERY) {
            return;
        }
        self.last_refresh = Some(Instant::now());

        if self.audio.is_none() {
            self.audio = Audio::new().inspect_err(|e| log::warn!("audio unavailable: {e}")).ok();
        }
        if let Some(audio) = &self.audio {
            self.default_id = audio.default_output_id().ok();
            match audio.outputs() {
                Ok(devices) => self.devices = devices,
                Err(e) => {
                    log::warn!("listing outputs failed: {e}");
                    self.audio = None;
                }
            }
        }
        self.read_volume();
        self.save_place();
        self.status = status::load(&paths::status_file());
        self.startup = startup::state();
        self.main_running = unsafe { FindWindowW(ipc::MAIN_CLASS, PCWSTR::null()) }.is_ok();

        if file_time(&self.path) != self.file_time {
            match settings::load(&self.path) {
                // Kept as they are, so a failed read cannot turn into saved
                // defaults; the file is read again on the next refresh.
                (_, Some(settings::LoadIssue::Io(e))) => log::warn!("reading the settings failed: {e}"),
                (loaded, issue) => {
                    if let Some(settings::LoadIssue::Corrupt { backup, .. }) = issue {
                        self.error = Some((self.texts().settings_corrupt)(&backup.display().to_string()));
                    }
                    self.file_time = file_time(&self.path);
                    self.saved = loaded.clone();
                    self.settings = loaded;
                }
            }
        }
    }

    fn save(&mut self) {
        // Marked as saved even on failure: the error shows, and the next
        // change tries again instead of every frame.
        self.saved = self.settings.clone();
        match settings::save(&self.path, &self.settings) {
            Ok(()) => {
                self.file_time = file_time(&self.path);
                self.error = None;
                ipc::notify_main(WM_RELOAD);
            }
            Err(e) => {
                log::error!("saving the settings failed: {e}");
                self.error = Some((self.texts().settings_save_failed)(&e.to_string()));
            }
        }
    }

    /// Once a second and on exit: a move or a resize shows here soon enough,
    /// and the normal rectangle stays right while the window is minimized.
    fn save_place(&mut self) {
        let Some(place) = self.hwnd.and_then(window_place::current) else {
            return;
        };
        if self.place != Some(place) {
            self.place = Some(place);
            window_place::save(place);
        }
    }

    fn toggle_fold(&mut self, fold: Fold) {
        self.open = if self.open.as_ref() == Some(&fold) {
            None
        } else {
            Some(fold)
        };
        self.read_volume();
    }

    /// Only the open display card shows the volume.
    fn read_volume(&mut self) {
        let open = self.open == Some(Fold::Display);
        self.volume = self
            .audio
            .as_ref()
            .filter(|_| open)
            .and_then(|audio| audio.volume().ok());
    }

    fn banners(&mut self, ui: &mut egui::Ui) {
        let t = self.texts();
        let palette = self.themes.palette(ui);
        if let Some(error) = &self.error {
            theme::warning_banner(ui, palette, |ui| {
                // Selectable for the backup path a corrupt file gives.
                ui.add(egui::Label::new(RichText::new(error).color(palette.error)).selectable(true));
            });
        }
        if !self.main_running {
            theme::warning_banner(ui, palette, |ui| {
                theme::labelled(ui, t.not_running, None, |ui| {
                    if ui.button(t.start_app).clicked()
                        && let Ok(exe) = std::env::current_exe()
                    {
                        let _ = std::process::Command::new(exe).spawn();
                    }
                });
            });
        }
        if self.audio.is_none() {
            theme::warning_banner(ui, palette, |ui| {
                ui.label(RichText::new(t.audio_unavailable).color(palette.warning));
            });
        }
        if self.settings.check_updates
            && let Some(release) = &self.status.update
        {
            theme::accent_banner(ui, palette, |ui| {
                theme::labelled(ui, (t.update_available)(&release.version), None, |ui| {
                    ui.hyperlink_to(t.see_release, &release.url);
                });
            });
        }
    }

    fn outputs_section(&mut self, ui: &mut egui::Ui) {
        let (lang, t) = (self.lang(), self.texts());
        let palette = self.themes.palette(ui);
        theme::heading(ui, t.outputs_heading);

        let capturing = self.capture.as_ref().map(|c| (c.target, c.remaining()));
        let mut event = None;
        for index in 0..self.settings.outputs.len() {
            let duplicate_of = duplicate_hotkey(&self.settings.outputs, index).map(|o| o.name.clone());
            let refused = self.status.hotkey_errors.contains_key(&self.settings.outputs[index].id);
            let (state, kind) = device_state(&self.settings.outputs[index], &self.devices, self.default_id.as_deref());
            let icon = output_icon(kind);
            let output = &mut self.settings.outputs[index];
            let open = self.open.as_ref() == Some(&Fold::Output(output.id.clone()));
            let captured = capturing
                .filter(|(target, _)| *target == CaptureTarget::Output(index))
                .map(|(_, remaining)| remaining);
            let reveal = self.reveal && open;
            ui.add_enabled_ui(capturing.is_none() || captured.is_some(), |ui| {
                theme::fold_card(ui, palette, reveal, |ui| {
                    let (clicked, action) = theme::fold_header(
                        ui,
                        palette,
                        open || captured.is_some(),
                        theme::Header {
                            name: &output.name,
                            height: theme::HEADER_TWO_LINES,
                            leading: if state.is_default() {
                                Leading::Badged(icon)
                            } else if state.connected() {
                                Leading::Icon(icon, palette.text)
                            } else {
                                Leading::Icon(icon, palette.secondary)
                            },
                        },
                        |ui| {
                            ui.vertical(|ui| {
                                let name = RichText::new(&output.name);
                                ui.label(if state.connected() {
                                    name
                                } else {
                                    name.color(palette.secondary)
                                });
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    ui.label(theme::help(palette, state.label(t)));
                                    if state.is_default() {
                                        ui.label(theme::help(palette, " · "));
                                        ui.label(theme::accented(palette, t.default_output));
                                    }
                                });
                            });
                        },
                        |ui| {
                            if open || captured.is_some() {
                                return None;
                            }
                            match &output.hotkey {
                                Some(hotkey) => {
                                    keycaps(ui, palette, hotkey, lang);
                                    None
                                }
                                None => ui.button(t.set_key).clicked().then_some(OutputAction::Capture),
                            }
                        },
                    );
                    let mut action = action.or((clicked && captured.is_none()).then_some(OutputAction::Toggle));
                    if let Some(remaining) = captured {
                        if capture_box(ui, palette, t, remaining) {
                            action = Some(OutputAction::StopCapture);
                        }
                    } else if open {
                        let controls = theme::fold_row(ui, palette, t.shortcut, None, |ui| {
                            hotkey_controls(ui, palette, output.hotkey.as_ref(), lang)
                        });
                        action = action.or(controls);
                    }
                    hotkey_messages(
                        ui,
                        palette,
                        output.hotkey.as_ref(),
                        duplicate_of.as_deref(),
                        refused,
                        lang,
                    );
                    if open && captured.is_none() {
                        theme::fold_row(ui, palette, t.communications, None, |ui| {
                            switch(ui, palette, &mut output.communications, t.communications, t);
                        });
                        // At the bottom, away from the header: a double click
                        // that opens the card cannot land on it.
                        let remove =
                            theme::fold_body(ui, palette, |ui| theme::remove_button(ui, palette, t.remove).clicked());
                        if remove {
                            action = Some(OutputAction::Remove);
                        }
                    }
                    if let Some(action) = action {
                        event = Some((index, action));
                    }
                });
            });
        }

        let Some((index, action)) = event else { return };
        let fold = Fold::Output(self.settings.outputs[index].id.clone());
        match action {
            OutputAction::Toggle => self.toggle_fold(fold),
            OutputAction::Capture => {
                self.open = Some(fold);
                self.start_capture(CaptureTarget::Output(index), ui.ctx());
            }
            OutputAction::StopCapture => self.capture = None,
            OutputAction::Clear => self.settings.outputs[index].hotkey = None,
            OutputAction::Remove => {
                // Indexes shift: a capture in progress would land on another output.
                self.capture = None;
                self.open = None;
                self.settings.outputs.remove(index);
            }
        }
    }

    fn add_section(&mut self, ui: &mut egui::Ui) {
        let t = self.texts();
        let palette = self.themes.palette(ui);
        let open = self.open == Some(Fold::Add);
        let available: Vec<&DeviceInfo> = self
            .devices
            .iter()
            .filter(|d| d.active && !self.settings.outputs.iter().any(|o| o.id == d.id))
            .collect();
        let any_connected = self.devices.iter().any(|d| d.active);
        let mut toggled = false;
        let mut added = None;
        ui.add_enabled_ui(self.capture.is_none(), |ui| {
            theme::fold_card(ui, palette, self.reveal && open, |ui| {
                (toggled, ()) = theme::fold_header(
                    ui,
                    palette,
                    open,
                    theme::Header {
                        name: t.add_output,
                        height: theme::HEADER_ONE_LINE,
                        leading: Leading::Icon(Icon::Add, palette.accent),
                    },
                    |ui| {
                        ui.label(RichText::new(t.add_output).color(palette.accent));
                    },
                    |_| {},
                );
                if !open {
                    return;
                }
                if available.is_empty() {
                    let message = if any_connected {
                        t.nothing_to_add
                    } else {
                        t.no_output_connected
                    };
                    theme::fold_body(ui, palette, |ui| ui.label(theme::help(palette, message)));
                }
                for device in &available {
                    theme::fold_row(ui, palette, &device.name, None, |ui| {
                        if ui.button(t.add).clicked() {
                            added = Some((*device).clone());
                        }
                    });
                }
            });
        });
        if let Some(device) = added {
            self.open = Some(Fold::Output(device.id.clone()));
            self.settings.outputs.push(OutputBinding {
                id: device.id,
                name: device.name,
                hotkey: None,
                communications: false,
            });
        } else if toggled {
            self.toggle_fold(Fold::Add);
        }
    }

    fn next_output_section(&mut self, ui: &mut egui::Ui) {
        let (lang, t) = (self.lang(), self.texts());
        let palette = self.themes.palette(ui);
        let open = self.open == Some(Fold::NextOutput);
        let captured = self
            .capture
            .as_ref()
            .filter(|c| c.target == CaptureTarget::NextOutput)
            .map(ActiveCapture::remaining);
        let duplicate_of = next_output_duplicate(&self.settings).map(|o| o.name.clone());
        let refused = self.status.next_output_error.is_some();
        let hotkey = self.settings.next_output_hotkey;
        let enabled = self.capture.is_none() || captured.is_some();
        let action = ui.add_enabled_ui(enabled, |ui| {
            theme::fold_card(ui, palette, self.reveal && open, |ui| {
                let (clicked, header_action) = theme::fold_header(
                    ui,
                    palette,
                    open || captured.is_some(),
                    theme::Header {
                        name: t.next_output_heading,
                        height: theme::HEADER_ONE_LINE,
                        leading: Leading::Icon(Icon::Next, palette.text),
                    },
                    |ui| {
                        ui.label(t.next_output_heading);
                    },
                    |ui| {
                        if open || captured.is_some() {
                            return None;
                        }
                        match &hotkey {
                            Some(hotkey) => {
                                keycaps(ui, palette, hotkey, lang);
                                None
                            }
                            None => ui.button(t.set_key).clicked().then_some(OutputAction::Capture),
                        }
                    },
                );
                let mut action = header_action.or((clicked && captured.is_none()).then_some(OutputAction::Toggle));
                if let Some(remaining) = captured {
                    if capture_box(ui, palette, t, remaining) {
                        action = Some(OutputAction::StopCapture);
                    }
                } else if open {
                    let help = Some(theme::help(palette, t.next_output_help));
                    let controls = theme::fold_row(ui, palette, t.shortcut, help, |ui| {
                        hotkey_controls(ui, palette, hotkey.as_ref(), lang)
                    });
                    action = action.or(controls);
                }
                hotkey_messages(ui, palette, hotkey.as_ref(), duplicate_of.as_deref(), refused, lang);
                action
            })
        });
        match action.inner {
            Some(OutputAction::Toggle) => self.toggle_fold(Fold::NextOutput),
            Some(OutputAction::Capture) => {
                self.open = Some(Fold::NextOutput);
                self.start_capture(CaptureTarget::NextOutput, ui.ctx());
            }
            Some(OutputAction::StopCapture) => self.capture = None,
            Some(OutputAction::Clear) => self.settings.next_output_hotkey = None,
            Some(OutputAction::Remove) | None => {}
        }
    }

    fn wheel_section(&mut self, ui: &mut egui::Ui) {
        let t = self.texts();
        let palette = self.themes.palette(ui);
        let open = self.open == Some(Fold::Wheel);
        let settings = &mut self.settings;
        let mut toggled = false;
        ui.add_enabled_ui(self.capture.is_none(), |ui| {
            theme::fold_card(ui, palette, self.reveal && open, |ui| {
                (toggled, ()) = theme::fold_header(
                    ui,
                    palette,
                    open,
                    theme::Header {
                        name: &format!("Win {}", t.wheel_heading),
                        height: theme::HEADER_ONE_LINE,
                        leading: Leading::Icon(Icon::Mouse, palette.text),
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        theme::keycap(ui, palette, "Win");
                        ui.label(t.wheel_heading);
                    },
                    |_| {},
                );
                if !open {
                    return;
                }
                let step = &mut settings.volume_step;
                theme::fold_row(ui, palette, t.volume_step, None, |ui| {
                    ui.label((t.percent)(i32::from(*step)));
                    ui.add(egui::Slider::new(step, STEP_RANGE).show_value(false));
                });
                theme::fold_row(ui, palette, t.fine_step, None, |ui| {
                    switch(ui, palette, &mut settings.fine_step, t.fine_step, t);
                });
                theme::fold_row(ui, palette, t.middle_click_mute, None, |ui| {
                    switch(ui, palette, &mut settings.middle_click_mute, t.middle_click_mute, t);
                });
            });
        });
        if toggled {
            self.toggle_fold(Fold::Wheel);
        }
    }

    fn display_section(&mut self, ui: &mut egui::Ui) {
        let (lang, t) = (self.lang(), self.texts());
        let palette = self.themes.palette(ui);
        let open = self.open == Some(Fold::Display);
        let volume = self.volume;
        let osd = &mut self.settings.osd;
        let mut toggled = false;
        ui.add_enabled_ui(self.capture.is_none(), |ui| {
            theme::fold_card(ui, palette, self.reveal && open, |ui| {
                (toggled, ()) = theme::fold_header(
                    ui,
                    palette,
                    open,
                    theme::Header {
                        name: t.display_heading,
                        height: theme::HEADER_ONE_LINE,
                        leading: Leading::Icon(Icon::Monitor, palette.text),
                    },
                    |ui| {
                        ui.label(t.display_heading);
                    },
                    |_| {},
                );
                if !open {
                    return;
                }
                let preview = self
                    .preview
                    .get_or_insert_with(|| Preview::new(self.themes.display_accent()));
                ui.add_enabled_ui(osd.enabled, |ui| {
                    theme::fold_body(ui, palette, |ui| preview.show(ui, osd, lang, volume));
                });
                theme::fold_row(ui, palette, t.display_enabled, None, |ui| {
                    switch(ui, palette, &mut osd.enabled, t.display_enabled, t);
                });
                ui.add_enabled_ui(osd.enabled, |ui| {
                    theme::fold_row(ui, palette, t.style, None, |ui| {
                        theme::segmented(ui, palette, &mut osd.style, &OsdStyle::ALL.map(|s| (s, s.label(lang))));
                    });
                    theme::fold_row(ui, palette, t.position, None, |ui| {
                        let choices = OsdPosition::ALL.map(|p| (p, p.label(lang)));
                        theme::segmented(ui, palette, &mut osd.position, &choices);
                    });
                    theme::fold_row(ui, palette, t.screen, None, |ui| {
                        let choices = OsdScreen::ALL.map(|s| (s, s.label(lang)));
                        theme::segmented(ui, palette, &mut osd.screen, &choices);
                    });
                    theme::fold_row(ui, palette, t.duration, None, |ui| {
                        ui.label((t.seconds)(osd.duration_ms / 100));
                        let slider = egui::Slider::new(&mut osd.duration_ms, OSD_DURATION_MS).step_by(100.0);
                        if ui.add(slider.show_value(false)).changed() {
                            preview.replay();
                        }
                    });
                    theme::fold_row(ui, palette, t.opacity, None, |ui| {
                        ui.label((t.percent)(i32::from(osd.opacity)));
                        let slider = egui::Slider::new(&mut osd.opacity, OSD_OPACITY).step_by(5.0);
                        ui.add(slider.show_value(false));
                    });
                    theme::fold_row(ui, palette, t.hide_in_fullscreen, None, |ui| {
                        switch(ui, palette, &mut osd.hide_in_fullscreen, t.hide_in_fullscreen, t);
                    });
                });
            });
        });
        if toggled {
            self.toggle_fold(Fold::Display);
        }
    }

    fn general_section(&mut self, ui: &mut egui::Ui) {
        let t = self.texts();
        let palette = self.themes.palette(ui);
        let open = self.open == Some(Fold::General);
        let disabled_by_windows = self.startup == StartupState::DisabledByWindows;
        let mut startup = self.startup == StartupState::On;
        let language = &mut self.settings.language;
        let mut toggled = false;
        let mut startup_changed = false;
        ui.add_enabled_ui(self.capture.is_none(), |ui| {
            theme::fold_card(ui, palette, self.reveal && open, |ui| {
                (toggled, ()) = theme::fold_header(
                    ui,
                    palette,
                    open,
                    theme::Header {
                        name: t.general_heading,
                        height: theme::HEADER_ONE_LINE,
                        leading: Leading::Icon(Icon::Settings, palette.text),
                    },
                    |ui| {
                        ui.label(t.general_heading);
                    },
                    |_| {},
                );
                if !open {
                    return;
                }
                theme::fold_row(ui, palette, t.language, None, |ui| {
                    let choices: Vec<_> = std::iter::once((None, t.language_windows))
                        .chain(Lang::ALL.iter().map(|&l| (Some(l), l.native_name())))
                        .collect();
                    theme::segmented(ui, palette, language, &choices);
                });
                let help = disabled_by_windows.then(|| theme::note(t.startup_disabled_by_windows, palette.warning));
                startup_changed = theme::fold_row(ui, palette, t.startup_checkbox, help, |ui| {
                    switch(ui, palette, &mut startup, t.startup_checkbox, t)
                });
                theme::fold_row(ui, palette, t.logs, None, |ui| {
                    if ui.button(t.open_folder).clicked() {
                        let dir = paths::log_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        shell::open(&dir.display().to_string());
                    }
                });
            });
        });
        if startup_changed {
            if let Err(e) = startup::set(startup) {
                log::error!("changing the startup entry failed: {e}");
                self.error = Some((t.startup_failed)(&e.to_string()));
            }
            self.startup = startup::state();
        }
        if toggled {
            self.toggle_fold(Fold::General);
        }
    }

    fn about_section(&mut self, ui: &mut egui::Ui) {
        let t = self.texts();
        let logo = self.logo(ui.ctx());
        let palette = self.themes.palette(ui);
        let open = self.open == Some(Fold::About);
        let check_updates = &mut self.settings.check_updates;
        let mut toggled = false;
        ui.add_enabled_ui(self.capture.is_none(), |ui| {
            theme::fold_card(ui, palette, self.reveal && open, |ui| {
                (toggled, ()) = theme::fold_header(
                    ui,
                    palette,
                    open,
                    theme::Header {
                        name: t.about_heading,
                        height: theme::HEADER_TWO_LINES,
                        leading: logo
                            .as_ref()
                            .map_or(Leading::Icon(Icon::Info, palette.text), Leading::Image),
                    },
                    |ui| {
                        ui.vertical(|ui| {
                            ui.label(t.about_heading);
                            let version = format!("{} {}", t.version, env!("CARGO_PKG_VERSION"));
                            ui.label(theme::help(palette, &version));
                        });
                    },
                    |_| {},
                );
                if !open {
                    return;
                }
                let repository = env!("CARGO_PKG_REPOSITORY");
                let help = Some(theme::help(palette, t.check_updates_help));
                theme::fold_row(ui, palette, t.check_updates, help, |ui| {
                    switch(ui, palette, check_updates, t.check_updates, t);
                });
                theme::fold_row(ui, palette, t.source_code, None, |ui| {
                    ui.hyperlink_to("GitHub", repository);
                });
                theme::fold_row(ui, palette, t.report_problem, None, |ui| {
                    ui.hyperlink_to(t.open_issue, format!("{repository}/issues/new/choose"));
                });
            });
        });
        if toggled {
            self.toggle_fold(Fold::About);
        }
    }
}

impl eframe::App for SettingsApp {
    fn on_exit(&mut self) {
        self.save_place();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // eframe shows the window once the first frame is drawn, so the
        // second one starts with the window on screen.
        match ui.ctx().cumulative_frame_nr() {
            0 => ui.ctx().request_repaint(),
            1 if !self.shown_logged => {
                self.shown_logged = true;
                match since_process_start() {
                    Some(elapsed) => {
                        log::info!(
                            "settings window shown {} ms after the process started",
                            elapsed.as_millis()
                        )
                    }
                    None => log::info!("settings window shown"),
                }
            }
            _ => {}
        }
        self.refresh();
        ui.ctx().request_repaint_after(REFRESH_EVERY);

        let open_before = self.open.clone();
        let capturing_before = self.capture.is_some();
        self.poll_capture();
        if self.capture.is_some() {
            // The countdown moves.
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
        let lang = self.lang();
        if lang != self.title_lang {
            self.title_lang = lang;
            let title = lang.texts().settings_title.into();
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
        let page = egui::Frame::new().fill(ui.visuals().panel_fill);
        egui::CentralPanel::default().frame(page).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Frame::new().inner_margin(PAGE_MARGIN).show(ui, |ui| {
                    // The gap between cards.
                    ui.spacing_mut().item_spacing.y = 4.0;
                    self.banners(ui);
                    self.outputs_section(ui);
                    self.add_section(ui);
                    self.next_output_section(ui);
                    theme::heading(ui, self.texts().volume_section);
                    self.wheel_section(ui);
                    self.display_section(ui);
                    theme::heading(ui, self.texts().app_section);
                    self.general_section(ui);
                    self.about_section(ui);
                });
            });
        });
        // A slider being dragged is saved once, when it is released: each
        // save makes the background process register every shortcut again.
        let dragging = ui.ctx().input(|i| i.pointer.any_down());
        let save = self.settings != self.saved && !dragging;
        if save {
            self.save();
        }
        // This pass drew the state from before the click: without a new
        // pass, the change would only show at the next mouse move.
        self.reveal = self.open.is_some() && self.open != open_before;
        if save || self.open != open_before || self.capture.is_some() != capturing_before {
            ui.ctx().request_repaint();
        }
    }
}

/// Where a saved output stands, for its card.
enum DeviceState {
    /// `default`: it is the Windows default output right now.
    Connected {
        default: bool,
    },
    Disconnected,
    NotFound,
}

impl DeviceState {
    fn label(&self, t: &'static Texts) -> &'static str {
        match self {
            Self::Connected { .. } => t.connected,
            Self::Disconnected => t.disconnected,
            Self::NotFound => t.not_found,
        }
    }

    fn connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    fn is_default(&self) -> bool {
        matches!(self, Self::Connected { default: true })
    }
}

/// The state of a saved output, and its kind, from its device even when unplugged.
fn device_state(output: &OutputBinding, devices: &[DeviceInfo], default_id: Option<&str>) -> (DeviceState, OutputKind) {
    match resolve(&output.id, &output.name, devices) {
        Resolution::Ready(device) | Resolution::Moved(device) => (
            DeviceState::Connected {
                default: default_id == Some(device.id.as_str()),
            },
            device.kind,
        ),
        Resolution::Unavailable(known) => (DeviceState::Disconnected, known.map(|d| d.kind).unwrap_or_default()),
        Resolution::Unknown => (DeviceState::NotFound, OutputKind::default()),
    }
}

fn output_icon(kind: OutputKind) -> Icon {
    match kind {
        OutputKind::Speakers => Icon::Speakers,
        OutputKind::Headphones => Icon::Headphones,
        OutputKind::Headset => Icon::Headset,
        OutputKind::Display => Icon::Display,
    }
}

/// The fold open in the window: one at a time.
#[derive(Clone, PartialEq, Eq)]
enum Fold {
    /// The output with this ID.
    Output(String),
    Add,
    NextOutput,
    Wheel,
    Display,
    General,
    About,
}

enum OutputAction {
    Toggle,
    Capture,
    StopCapture,
    Clear,
    Remove,
}

/// The keys of a shortcut, added right to left.
fn keycaps(ui: &mut egui::Ui, palette: &Palette, hotkey: &Hotkey, lang: Lang) {
    ui.spacing_mut().item_spacing.x = 4.0;
    for key in keys::describe(hotkey, lang).iter().rev() {
        theme::keycap(ui, palette, key);
    }
}

/// The shortcut's keys and buttons, added right to left.
fn hotkey_controls(ui: &mut egui::Ui, palette: &Palette, hotkey: Option<&Hotkey>, lang: Lang) -> Option<OutputAction> {
    let t = lang.texts();
    let mut action = None;
    match hotkey {
        Some(hotkey) => {
            if ui.button(t.clear).clicked() {
                action = Some(OutputAction::Clear);
            }
            if ui.button(t.change).clicked() {
                action = Some(OutputAction::Capture);
            }
            keycaps(ui, palette, hotkey, lang);
        }
        None => {
            if ui.button(t.set).clicked() {
                action = Some(OutputAction::Capture);
            }
            ui.label(RichText::new(t.no_shortcut).color(palette.secondary));
        }
    }
    action
}

/// The box that replaces the shortcut while a capture waits for keys.
/// Returns `true` when Cancel is clicked.
fn capture_box(ui: &mut egui::Ui, palette: &Palette, t: &'static Texts, remaining: f32) -> bool {
    theme::fold_body(ui, palette, |ui| {
        theme::waiting_frame(ui, palette, |ui| {
            let cancel = theme::labelled(
                ui,
                theme::strong(t.capture_prompt),
                Some(theme::help(palette, t.capture_cancel_hint)),
                |ui| ui.button(t.cancel).clicked(),
            );
            ui.add_space(6.0);
            theme::countdown(ui, palette, remaining);
            cancel
        })
    })
}

/// A switch with its state written next to it, added right to left.
fn switch(ui: &mut egui::Ui, palette: &Palette, on: &mut bool, label: &str, t: &'static Texts) -> bool {
    let changed = theme::toggle(ui, palette, on, label).changed();
    ui.label(if *on { t.on } else { t.off });
    changed
}

fn hotkey_messages(
    ui: &mut egui::Ui,
    palette: &Palette,
    hotkey: Option<&Hotkey>,
    duplicate_of: Option<&str>,
    refused: bool,
    lang: Lang,
) {
    let Some(hotkey) = hotkey else { return };
    let t = lang.texts();
    if let Err(e) = hotkey.validate() {
        theme::fold_message(ui, palette, e.message(lang), palette.error);
    } else if let Some(other) = duplicate_of {
        theme::fold_message(ui, palette, &(t.duplicate_shortcut)(other), palette.error);
    } else if refused {
        theme::fold_message(ui, palette, t.shortcut_refused, palette.error);
    }
    for warning in hotkey.warnings() {
        theme::fold_message(ui, palette, warning.message(lang), palette.warning);
    }
}

fn window_hwnd(cc: &eframe::CreationContext) -> Option<HWND> {
    use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// From the creation of this process, which counts what loading the
/// executable costs.
fn since_process_start() -> Option<Duration> {
    let mut creation = FILETIME::default();
    let (mut exit, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit, &mut kernel, &mut user) }.ok()?;
    let now = unsafe { GetSystemTimePreciseAsFileTime() };
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // FILETIME counts 100 ns ticks.
    Some(Duration::from_nanos(ticks(now).checked_sub(ticks(creation))? * 100))
}

fn file_time(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}
