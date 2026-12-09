//! The window and the tray icon.
//!
//! The UI thread never touches hardware: it describes what the zones should
//! look like and hands that to the device worker.

use std::cell::RefCell;
use std::fs::File;
use std::rc::Rc;
use std::time::Duration;

use frugalrgb_core::engine::{self, Card};
use frugalrgb_core::store::{self, Calibration, Config, Preset, Presets, ZoneState, NO_PRESET};
use frugalrgb_core::transport::SharedBus;
use frugalrgb_core::worker::{Command, Event, Worker};
use frugalrgb_core::{detect, diagnostics, Correction, DeviceInfo, Mode, Rgb};

use crate::tray::TrayIcon;
use crate::{autostart, logging};
use slint::{Color, ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

slint::include_modules!();

/// The pages the About box opens, in the order of its rows.
const LINKS: [&str; 3] =
    ["https://github.com/emaspa/frugalRGB", "https://buymeacoffee.com/emaspa", "https://ko-fi.com/emaspa"];

/// Hand one of [`LINKS`] to the desktop's browser.
fn open_link(index: i32) {
    let Some(url) = usize::try_from(index).ok().and_then(|i| LINKS.get(i)) else { return };
    #[cfg(windows)]
    let opener = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = std::process::Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]).creation_flags(CREATE_NO_WINDOW);
        command
    };
    #[cfg(not(windows))]
    let opener = {
        let mut command = std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" });
        command.arg(url);
        command
    };
    let mut opener = opener;
    match opener.spawn() {
        // Collect the helper when it is done, without waiting for it here
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => log::warn!("Could not open {url}: {e}"),
    }
}

/// Effect names as shown, in menu order. Gradient is only offered when a
/// device has a zone that takes per-LED colours.
const EFFECTS: [(&str, Mode); 7] = [
    ("Static", Mode::Static),
    ("Breathing", Mode::Breathing),
    ("Color Cycle", Mode::ColorCycle),
    ("Rainbow", Mode::Rainbow),
    ("Strobe", Mode::Strobe),
    ("Gradient", Mode::Gradient),
    ("Off", Mode::Off),
];

/// The effects to offer for these devices.
fn effects_for(devices: &[DeviceInfo]) -> Vec<(&'static str, Mode)> {
    let per_led = devices.iter().any(|d| d.zones.iter().any(|z| z.leds > 0));
    EFFECTS.into_iter().filter(|(_, mode)| *mode != Mode::Gradient || per_led).collect()
}

fn rgb(color: Color) -> Rgb {
    [color.red(), color.green(), color.blue()]
}

fn color([r, g, b]: Rgb) -> Color {
    Color::from_rgb_u8(r, g, b)
}

fn strings(items: impl IntoIterator<Item = impl Into<SharedString>>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.into_iter().map(Into::into).collect::<Vec<_>>()))
}

/// `#RRGGBB`, `RRGGBB` or `R,G,B`.
fn parse_color(text: &str) -> Option<Rgb> {
    let text = text.trim();
    let hex = text.strip_prefix('#').unwrap_or(text);
    if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let channel = |i| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        return Some([channel(0)?, channel(2)?, channel(4)?]);
    }
    let parts: Vec<u8> = text
        .split([',', ' '])
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u16>().map(|v| v.min(255) as u8))
        .collect::<Result<_, _>>()
        .ok()?;
    <[u8; 3]>::try_from(parts).ok()
}

/// The app icon as RGBA pixels: red, green and blue discs that mix where
/// they overlap, on a transparent background.
fn icon_rgba(size: u32) -> Vec<u8> {
    let s = size as f32;
    let (cx, cy) = (s / 2.0, s / 2.0);
    let radius = s * 0.32;
    let spread = s * 0.16;
    let centers = [
        (cx, cy - spread),
        (cx - spread * 0.87, cy + spread * 0.5),
        (cx + spread * 0.87, cy + spread * 0.5),
    ];
    let glow = s / 10.0;

    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for i in 0..size * size {
        let (x, y) = ((i % size) as f32 + 0.5, (i / size) as f32 + 0.5);
        let channel = |(ox, oy): (f32, f32)| {
            let distance = ((x - ox).powi(2) + (y - oy).powi(2)).sqrt();
            let disc = (radius - distance + 0.5).clamp(0.0, 1.0);
            let halo = (1.0 - (distance - radius) / glow).clamp(0.0, 1.0).powi(2);
            ((0.7 * disc + 0.3 * halo.max(disc)) * 255.0) as u8
        };
        let (r, g, b) = (channel(centers[0]), channel(centers[1]), channel(centers[2]));
        // Black is where nothing is drawn: make it transparent
        let alpha = (0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b)) as u8;
        pixels.extend([r, g, b, alpha.max(r.max(g).max(b) / 2)]);
    }
    pixels
}

fn app_icon(size: u32) -> slint::Image {
    slint::Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&icon_rgba(size), size, size))
}

/// Only one frugalRGB may drive the devices. `None` means another one holds
/// the lock. The lock file is the one the Python versions used, so they are
/// kept out as well.
fn single_instance_lock() -> Result<Option<File>, String> {
    let path = std::env::temp_dir().join("frugalrgb.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(file.try_lock().is_ok().then_some(file))
}

/// Settings that have to be in place before the first window exists.
#[cfg(target_os = "linux")]
fn prepare_backend() {
    use slint::winit_030::winit::platform::startup_notify::WindowAttributesExtStartupNotify;
    use slint::winit_030::winit::window::ActivationToken;

    // Every window opened by a tray click takes that click's token along
    let mut selector = slint::BackendSelector::new().with_winit_window_attributes_hook(|attributes| {
        match crate::tray::take_activation_token() {
            Some(token) => attributes.with_activation_token(ActivationToken::from_raw(token)),
            None => attributes,
        }
    });
    if prefer_x11() {
        use slint::winit_030::winit::event_loop::EventLoop;
        use slint::winit_030::winit::platform::x11::EventLoopBuilderExtX11;

        log::debug!("GNOME: using X11, so the titlebar is the desktop's own");
        let mut builder = EventLoop::<slint::winit_030::SlintEvent>::with_user_event();
        builder.with_x11();
        selector = selector.with_winit_event_loop_builder(builder);
    }
    let selected = selector.select();
    if let Err(e) = selected {
        log::warn!("{e}");
    }

    // The desktop finds the icon and the launcher entry through this id:
    // it is the name of the installed frugalrgb.desktop
    if let Err(e) = slint::set_xdg_app_id("frugalrgb") {
        log::warn!("{e}");
    }
}

/// GNOME gives Wayland windows no titlebar (no server-side decorations), so
/// winit draws its own, which ignores the desktop theme and button layout.
/// Through XWayland the window gets GNOME's real titlebar instead.
/// `FRUGALRGB_WAYLAND=1` keeps native Wayland.
#[cfg(target_os = "linux")]
fn prefer_x11() -> bool {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let gnome = std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|desktops| desktops.split(':').any(|d| d.eq_ignore_ascii_case("GNOME")));
    gnome && set("WAYLAND_DISPLAY") && set("DISPLAY") && !set("FRUGALRGB_WAYLAND")
}

#[cfg(not(target_os = "linux"))]
fn prepare_backend() {}

/// Put the window in front of the user, whatever state it is in.
pub(crate) fn bring_up(window: &MainWindow) {
    log::debug!("show window (visible: {})", window.window().is_visible());
    // A program cannot raise a window it already has: Wayland only lets a
    // new window come to the front, and only with the token of the click
    // that asked for it. So whatever exists is closed first, whether it is
    // minimized, buried under other windows or was never put on screen. The
    // show-then-hide makes Slint give up the window in all three cases.
    #[cfg(target_os = "linux")]
    {
        let _ = window.show();
        let _ = window.hide();
    }
    window.window().set_minimized(false);
    if let Err(e) = window.show() {
        log::error!("Could not show the window: {e}");
    }
}

/// Slint gives every window a native one as soon as the event loop starts,
/// shown or not. Wayland has no hidden windows, so starting in the tray left
/// one that was never mapped, and Plasma listed it in the task manager as an
/// entry nobody could close. Once it exists, show-then-hide makes Slint
/// destroy it. Nothing is drawn in between, so it never reaches the screen.
#[cfg(target_os = "linux")]
fn release_hidden_window(window: &MainWindow) {
    use slint::winit_030::WinitWindowAccessor;

    let window = window.clone_strong();
    let release = slint::spawn_local(async move {
        if window.window().winit_window().await.is_ok() && !window.window().is_visible() {
            log::debug!("releasing the native window of the hidden start");
            let _ = window.show();
            let _ = window.hide();
        }
    });
    if let Err(e) = release {
        log::warn!("{e}");
    }
}

#[cfg(not(target_os = "linux"))]
fn release_hidden_window(_window: &MainWindow) {}

/// Where a second copy asks the running one to show its window.
#[cfg(unix)]
fn wake_socket() -> std::path::PathBuf {
    std::env::temp_dir().join("frugalrgb.sock")
}

/// Starting frugalRGB again while it runs should bring its window up, the
/// way clicking the tray icon does. The running copy waits for that here.
#[cfg(unix)]
fn listen_for_second_launch(window: slint::Weak<MainWindow>) {
    let path = wake_socket();
    let _ = std::fs::remove_file(&path);
    let listener = match std::os::unix::net::UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) => return log::warn!("{}: {e}", path.display()),
    };
    let waiting = std::thread::Builder::new().name("frugalrgb-wake".into()).spawn(move || {
        for _knock in listener.incoming().flatten() {
            let _ = window.upgrade_in_event_loop(|window| bring_up(&window));
        }
    });
    if let Err(e) = waiting {
        log::warn!("Cannot wait for a second launch: {e}");
    }
}

#[cfg(not(unix))]
fn listen_for_second_launch(_window: slint::Weak<MainWindow>) {}

/// Ask the running copy to show its window. False when it cannot be reached.
fn wake_running_instance() -> bool {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(wake_socket()).is_ok()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Show a message in a small window of its own and wait for the user.
fn notice(message: &str) -> Result<(), String> {
    let fail = |e: slint::PlatformError| e.to_string();
    let window = NoticeWindow::new().map_err(fail)?;
    window.set_app_icon(app_icon(64));
    window.set_message(message.into());
    let weak = window.as_weak();
    window.on_dismissed(move || {
        if let Some(window) = weak.upgrade() {
            let _ = window.hide();
        }
    });
    window.run().map_err(fail)
}

struct App {
    window: slint::Weak<MainWindow>,
    tray: Option<TrayIcon>,
    devices: Vec<DeviceInfo>,
    /// What each device says about itself (firmware, address, ...).
    facts: Vec<Vec<(&'static str, String)>>,
    /// The memory's bus, which a diagnostics report scans.
    smbus: Option<SharedBus>,
    /// The effects menu, in order.
    effects: Vec<(&'static str, Mode)>,
    /// The device and zone behind each row of the zone list.
    card_zones: Vec<(usize, u8)>,
    cards: Rc<VecModel<ZoneCard>>,
    config: Config,
    presets: Presets,
    worker: Option<Worker>,
}

impl App {
    fn window(&self) -> MainWindow {
        self.window.upgrade().expect("the window outlives its callbacks")
    }

    fn send(&self, command: Command) {
        if let Some(worker) = &self.worker {
            worker.send(command);
        }
    }

    fn status(&self, text: impl Into<SharedString>) {
        self.window().set_status(text.into());
    }

    fn mode(&self) -> Mode {
        let index = usize::try_from(self.window().get_effect_index()).unwrap_or(0);
        self.effects.get(index).map_or(Mode::Static, |(_, mode)| *mode)
    }

    fn brush(&self) -> Rgb {
        rgb(self.window().get_brush())
    }

    fn show_brush(&self) {
        let [r, g, b] = self.brush();
        self.window().set_brush_text(format!("#{r:02X}{g:02X}{b:02X}   {r}, {g}, {b}").into());
    }

    fn set_brush(&self, shade: Rgb) {
        self.window().invoke_set_brush(color(shade));
        self.show_brush();
    }

    fn engine_cards(&self) -> Vec<Card> {
        self.cards
            .iter()
            .zip(&self.card_zones)
            .map(|(row, &(device, zone))| Card {
                device,
                zone,
                enabled: row.enabled,
                color: rgb(row.color),
                end: rgb(row.end),
            })
            .collect()
    }

    /// Offer Save to Hardware for the devices that can store the current
    /// effect, and say why the others cannot.
    fn refresh_save(&self) {
        let mode = self.mode();
        let (able, unable): (Vec<&DeviceInfo>, Vec<&DeviceInfo>) =
            self.devices.iter().filter(|d| d.supports_save).partition(|d| d.saves.contains(&mode));
        let window = self.window();
        window.set_save_enabled(!able.is_empty());
        window.set_save_targets(able.iter().map(|d| format!("  - {}", d.name)).collect::<Vec<_>>().join("\n").into());

        let hint = if unable.is_empty() {
            String::new()
        } else {
            let effect = self.effects.iter().find(|(_, m)| *m == mode).map_or("This effect", |(name, _)| name);
            let why = if mode == Mode::Gradient {
                "a gradient is sent from this PC, and the flash only holds one color per zone"
            } else {
                "frugalRGB runs this effect from the PC, so there is nothing on the device to store"
            };
            let names: Vec<&str> = unable.iter().map(|d| d.name.as_str()).collect();
            if able.is_empty() {
                format!("{effect} cannot be saved to hardware: {why}. Pick Static or an effect the device runs itself, or turn on Start at login.")
            } else {
                format!("{effect} cannot be saved on {}: {why}. Saving stores the other devices only.", names.join(", "))
            }
        };
        window.set_save_hint(hint.into());
    }

    /// Write what the cards show to the devices.
    fn apply(&self) {
        self.refresh_save();
        let mode = self.mode();
        if mode == Mode::Off {
            return self.send(Command::Off);
        }
        let cards = self.engine_cards();
        let mut plans = engine::resolve(&cards, &self.devices);
        if mode == Mode::Gradient {
            let layout = |device, zone| self.config.layout(&self.devices, device, zone);
            engine::gradients(&mut plans, &cards, &self.devices, layout);
        }
        log::info!("Applying: effect={} devices={}", mode.effect_name(), plans.len());
        self.send(Command::Apply { mode, speed: f64::from(self.window().get_speed()), plans });
    }

    /// The user moved the brush: every checked zone takes its colour.
    fn paint_checked(&self) {
        let shade = self.window().get_brush();
        for index in 0..self.cards.row_count() {
            let Some(mut row) = self.cards.row_data(index) else { continue };
            if row.enabled && row.color != shade {
                row.color = shade;
                self.cards.set_row_data(index, row);
            }
        }
        self.show_brush();
    }

    fn update_card(&self, index: i32, change: impl FnOnce(&mut ZoneCard)) {
        let Ok(index) = usize::try_from(index) else { return };
        if let Some(mut row) = self.cards.row_data(index) {
            change(&mut row);
            self.cards.set_row_data(index, row);
        }
    }

    /// The user typed what is plugged into a per-LED zone. It is a fact
    /// about the PC, not a look, so it goes to the config, not a preset.
    fn layout_edited(&mut self, index: i32, text: &str) {
        let Some(&(device, zone)) = usize::try_from(index).ok().and_then(|i| self.card_zones.get(i)) else {
            return;
        };
        let Some(info) = self.devices.get(device) else { return };
        let Some(zone) = info.zones.iter().find(|z| z.id == zone) else { return };
        // Keep the row in step, so a redrawn row shows what was typed
        self.update_card(index, |row| row.layout = text.into());

        // Saved as typed, even when it does not parse yet, so the config
        // never holds an earlier version of what is on screen
        match store::parse_layout(text) {
            None => self.status("LED counts look like 16,16,8 or 4x16, and 4x8@8 starts each fan at LED 8"),
            Some(rings) if rings.iter().map(|r| u32::from(r.leds)).sum::<u32>() > u32::from(zone.leds) => {
                self.status(format!("{} takes at most {} LEDs; the rest stay dark", zone.name, zone.leds));
            }
            Some(_) => self.status(SharedString::new()),
        }
        let key = store::zone_key(info, zone);
        if text.trim().is_empty() {
            self.config.led_layouts.shift_remove(&key);
        } else {
            self.config.led_layouts.insert(key, text.trim().to_string());
        }
        self.save_config();
    }

    // -- Calibration --

    fn calibration_device(&self) -> Option<&DeviceInfo> {
        self.devices.get(usize::try_from(self.window().get_calibration_device()).ok()?)
    }

    /// Show the selected device's calibration on the sliders.
    fn show_calibration(&self) {
        let Some(device) = self.calibration_device() else { return };
        let Correction([r, g, b]) = self.config.calibration.for_device(&device.name);
        let window = self.window();
        window.set_cal_r(r as f32);
        window.set_cal_g(g as f32);
        window.set_cal_b(b as f32);
    }

    fn calibration_changed(&mut self) {
        let window = self.window();
        let Ok(index) = usize::try_from(window.get_calibration_device()) else { return };
        let Some(name) = self.devices.get(index).map(|d| d.name.clone()) else { return };
        let triple = [window.get_cal_r(), window.get_cal_g(), window.get_cal_b()].map(f64::from);

        // An old config holds one triple for all devices: give each its own
        if let Calibration::Global(shared) = self.config.calibration {
            self.config.calibration =
                Calibration::PerDevice(self.devices.iter().map(|d| (d.name.clone(), shared)).collect());
        }
        if let Calibration::PerDevice(map) = &mut self.config.calibration {
            map.insert(name, triple);
        }
        self.send(Command::Calibrate { device: index, correction: Correction(triple) });
        self.apply();
    }

    // -- Presets --

    fn refresh_presets(&self) {
        let window = self.window();
        let names: Vec<&str> = std::iter::once(NO_PRESET).chain(self.presets.keys().map(String::as_str)).collect();
        let startup = self.config.startup_preset().and_then(|name| self.presets.get_index_of(name));
        window.set_presets(strings(names.iter().copied()));
        window.set_startup_index(startup.map_or(0, |i| i as i32 + 1));
        if let Some(tray) = &self.tray {
            tray.set_presets(self.presets.keys().cloned().collect());
        }
    }

    fn select_preset(&self, name: &str) {
        let Some((index, _, preset)) = self.presets.get_full(name) else { return };
        let window = self.window();

        let mode = preset.mode();
        window.set_effect_index(self.effects.iter().position(|(_, m)| *m == mode).unwrap_or(0) as i32);
        window.set_speed(preset.speed() as f32);

        for (row, card) in preset.cards(&self.devices).into_iter().enumerate() {
            if let Some(mut data) = self.cards.row_data(row) {
                data.enabled = card.enabled;
                data.color = color(card.color);
                data.end = color(card.end);
                self.cards.set_row_data(row, data);
            }
        }
        self.set_brush(preset.color);
        window.set_preset_index(index as i32 + 1);
        log::info!("Loaded preset: {name}");
        self.apply();
    }

    fn selected_preset(&self) -> Option<String> {
        let index = usize::try_from(self.window().get_preset_index()).ok()?.checked_sub(1)?;
        self.presets.get_index(index).map(|(name, _)| name.clone())
    }

    /// Save the current state under `name`, or over the selected preset
    /// when no name is given.
    fn save_preset(&mut self, name: &str) {
        let name = match name.trim() {
            "" => self.selected_preset(),
            NO_PRESET => None,
            typed => Some(typed.to_string()),
        };
        let Some(name) = name else {
            return self.status("Type a name for the new preset first");
        };

        let window = self.window();
        let devices = self
            .cards
            .iter()
            .zip(&self.card_zones)
            .filter_map(|(row, &(device, zone))| {
                let info = self.devices.get(device)?;
                let zone = info.zones.iter().find(|z| z.id == zone)?;
                // Only zones that can show a gradient keep an end colour
                let end = (zone.leds > 0 || zone.blend).then(|| rgb(row.end));
                Some((
                    store::zone_key(info, zone),
                    ZoneState { enabled: row.enabled, color: Some(rgb(row.color)), end },
                ))
            })
            .collect();
        let preset = Preset {
            color: self.brush(),
            effect: Some(self.mode().effect_name().to_string()),
            speed: Some(f64::from(window.get_speed())),
            devices,
        };
        self.presets.insert(name.clone(), preset);

        match store::save_presets(&store::presets_path(), &self.presets) {
            Ok(()) => self.status(format!("Saved preset \"{name}\"")),
            Err(e) => self.status(format!("Could not save the preset: {e}")),
        }
        self.refresh_presets();
        window.set_preset_index(self.presets.get_index_of(&name).map_or(0, |i| i as i32 + 1));
        window.set_preset_name(SharedString::new());
    }

    fn delete_preset(&mut self) {
        let Some(name) = self.selected_preset() else { return };
        self.presets.shift_remove(&name);
        match store::save_presets(&store::presets_path(), &self.presets) {
            Ok(()) => self.status(format!("Deleted preset \"{name}\"")),
            Err(e) => self.status(format!("Could not save the presets: {e}")),
        }
        if self.config.startup_preset() == Some(name.as_str()) {
            self.config.startup_preset = NO_PRESET.to_string();
            self.save_config();
        }
        self.window().set_preset_index(0);
        self.refresh_presets();
    }

    // -- Settings --

    fn save_config(&self) {
        if let Err(e) = store::save_config(&store::config_path(), &self.config) {
            log::error!("Failed to save config: {e}");
        }
    }

    fn options_changed(&mut self) {
        let window = self.window();
        self.config.off_on_close = window.get_off_on_close();
        self.config.minimize_to_tray = window.get_close_to_tray();
        self.config.start_minimized = window.get_start_minimized();
        self.save_config();
    }

    fn save_to_hardware(&self) {
        let mode = self.mode();
        let devices: Vec<usize> =
            self.devices.iter().enumerate().filter(|(_, d)| d.saves.contains(&mode)).map(|(i, _)| i).collect();
        self.status("Saving to hardware...");
        self.send(Command::Save { devices });
    }

    /// Write a diagnostics report next to the user's other files. The
    /// device thread collects it, as it owns the devices.
    fn diagnostics(&self) {
        let window = self.window();
        window.set_diagnostics_running(true);
        self.status("Collecting diagnostics...");

        let smbus = self.smbus.clone();
        let weak = self.window.clone();
        self.send(Command::Run(Box::new(move |controllers| {
            let report = diagnostics::report(controllers, smbus.as_ref(), &logging::recent());
            let outcome = match diagnostics::save(&report) {
                Ok(path) => {
                    format!("Diagnostics saved to:\n{}\n\nAttach this file to your bug report.", path.display())
                }
                Err(e) => format!("Could not save the diagnostics: {e}"),
            };
            let _ = weak.upgrade_in_event_loop(move |window| {
                window.set_diagnostics_running(false);
                window.set_status(SharedString::new());
                window.set_notice(outcome.into());
            });
        })));
    }

    /// Show what is known about the device picked in the test dialog.
    fn show_test_device(&self) {
        let window = self.window();
        let index = usize::try_from(window.get_test_device()).unwrap_or(0);
        let mut lines: Vec<String> = Vec::new();
        if let Some(device) = self.devices.get(index) {
            lines.push(format!("Zones: {}", device.zones.len()));
        }
        if let Some(facts) = self.facts.get(index) {
            lines.extend(facts.iter().map(|(label, value)| format!("{label}: {value}")));
        }
        window.set_test_facts(lines.join("\n").into());
        window.set_test_status(SharedString::new());
    }

    /// Run the colour test on the picked device, then put the cards back.
    fn run_test(&self) {
        let window = self.window();
        let Ok(index) = usize::try_from(window.get_test_device()) else { return };
        window.set_test_running(true);

        let weak = self.window.clone();
        self.send(Command::Run(Box::new(move |controllers| {
            let result = match controllers.get_mut(index) {
                Some(ctrl) => engine::test_colors(ctrl.as_mut(), Duration::from_millis(1300), |shade| {
                    let text = format!("Showing: {shade}");
                    let _ = weak.upgrade_in_event_loop(move |window| window.set_test_status(text.into()));
                }),
                None => Ok(()),
            };
            let done = match result {
                Ok(()) => "Done. Your colors are back.".to_string(),
                Err(e) => format!("The device did not take the test: {e}"),
            };
            let _ = weak.upgrade_in_event_loop(move |window| {
                window.set_test_status(done.into());
                window.set_test_running(false);
                window.invoke_apply();
            });
        })));
    }

    /// Remember the window's size while it is on screen.
    fn remember_size(&mut self) {
        let window = self.window();
        if window.window().is_visible() {
            let size = window.window().size().to_logical(window.window().scale_factor());
            self.config.set_window_size(size.width as u32, size.height as u32);
        }
    }

    /// Leave the program: settings are saved and the devices get their last
    /// write (lights off, if the user asked for that on close).
    fn quit(&mut self) {
        self.remember_size();
        self.save_config();
        if let Some(worker) = self.worker.take() {
            worker.shutdown(self.config.off_on_close);
        }
        // Dropping the tray removes the icon and lets the event loop end
        self.tray = None;
        let _ = slint::quit_event_loop();
    }
}

fn describe(event: Event) -> String {
    let (done, failures) = match event {
        Event::Applied { failures } => ("Applied", failures),
        Event::Saved { failures } => ("Settings saved to hardware flash", failures),
    };
    if failures.is_empty() {
        done.to_string()
    } else {
        failures.join("; ")
    }
}

/// Open the window (or just the tray icon) and run until the user quits.
pub fn run() -> Result<(), String> {
    prepare_backend();
    let Some(_lock) = single_instance_lock()? else {
        if wake_running_instance() {
            return Ok(());
        }
        return notice("frugalRGB is already running. Look for its icon in the system tray.");
    };
    let fail = |e: slint::PlatformError| e.to_string();

    let config = store::load_config(&store::config_path()).unwrap_or_else(|e| {
        log::error!("{e}");
        Config::default()
    });
    let presets = store::load_presets(&store::presets_path()).unwrap_or_else(|e| {
        log::error!("{e}");
        Presets::new()
    });

    let detect::Hardware { mut controllers, smbus } = detect::scan();
    config.calibrate(&mut controllers);
    let devices = DeviceInfo::all(&controllers);
    let facts = controllers.iter().map(|ctrl| ctrl.facts()).collect();
    log::info!("Found {} RGB device(s)", devices.len());

    let window = MainWindow::new().map_err(fail)?;
    window.set_app_icon(app_icon(256));
    window.set_version(concat!("v", env!("CARGO_PKG_VERSION")).into());
    let effects = effects_for(&devices);
    window.set_effects(strings(effects.iter().map(|(name, _)| *name)));
    window.set_devices(strings(devices.iter().map(|d| d.name.as_str())));
    window.set_no_devices_hint(
        if cfg!(windows) {
            "No RGB devices detected.\n\nClose other RGB software (Armoury Crate, RGB Fusion, Mystic Light) and start frugalRGB again. Memory RGB needs PawnIO and Run as administrator."
        } else {
            "No RGB devices detected.\n\nInstall the udev rules (70-frugalrgb.rules) for USB devices and join the 'i2c' group for memory RGB."
        }
        .into(),
    );
    window.set_can_save_hardware(devices.iter().any(|d| d.supports_save));
    window.set_off_on_close(config.off_on_close);
    window.set_close_to_tray(config.minimize_to_tray);
    window.set_start_minimized(config.start_minimized);
    window.set_autostart_supported(autostart::supported());
    window.set_start_at_login(autostart::enabled());
    if let Some((width, height)) = config.window_size() {
        window.set_start_width(width as f32);
        window.set_start_height(height as f32);
    }

    // One row per zone, device by device
    let mut card_zones = Vec::new();
    let mut rows = Vec::new();
    for (index, device) in devices.iter().enumerate() {
        for (position, zone) in device.zones.iter().enumerate() {
            card_zones.push((index, zone.id));
            let layout = config.led_layouts.get(&store::zone_key(device, zone)).cloned().unwrap_or_default();
            rows.push(ZoneCard {
                device: device.name.as_str().into(),
                zone: zone.name.as_str().into(),
                header: position == 0,
                enabled: true,
                color: Color::from_rgb_u8(255, 255, 255),
                addressable: zone.leds > 0,
                end: Color::from_rgb_u8(255, 255, 255),
                layout: layout.into(),
                strip: zone.strip,
                blend: zone.blend,
            });
        }
    }
    let cards = Rc::new(VecModel::from(rows));
    window.set_cards(ModelRc::from(Rc::clone(&cards)));

    // Device results come back on the worker's thread
    let status_target = window.as_weak();
    let worker = Worker::spawn(controllers, move |event| {
        let text = describe(event);
        let _ = status_target.upgrade_in_event_loop(move |window| window.set_status(text.into()));
    });

    let tray = match TrayIcon::new(window.as_weak(), icon_rgba(64), 64) {
        Ok(tray) => Some(tray),
        Err(e) => {
            log::warn!("No tray icon: {e}");
            None
        }
    };
    window.set_tray_available(tray.is_some());

    let app = Rc::new(RefCell::new(App {
        window: window.as_weak(),
        tray,
        devices,
        facts,
        smbus,
        effects,
        card_zones,
        cards,
        config,
        presets,
        worker: Some(worker),
    }));

    // -- Window callbacks --
    // Each handler borrows the app for the length of one UI event.
    macro_rules! on {
        ($setter:ident, |$app:ident $(, $arg:ident)*| $body:expr) => {{
            let shared = Rc::clone(&app);
            window.$setter(move |$($arg),*| {
                #[allow(unused_mut)]
                let mut $app = shared.borrow_mut();
                $body
            });
        }};
    }

    on!(on_card_toggled, |app, index, enabled| app.update_card(index, |row| row.enabled = enabled));
    on!(on_card_painted, |app, index| {
        let shade = app.window().get_brush();
        app.update_card(index, |row| {
            row.color = shade;
            row.enabled = true;
        });
    });
    on!(on_card_end_painted, |app, index| {
        let shade = app.window().get_brush();
        app.update_card(index, |row| {
            row.end = shade;
            row.enabled = true;
        });
    });
    on!(on_card_layout_edited, |app, index, text| app.layout_edited(index, &text));
    on!(on_brush_picked, |app| app.paint_checked());
    on!(on_hex_entered, |app, text| match parse_color(&text) {
        Some(shade) => {
            app.set_brush(shade);
            app.paint_checked();
        }
        None => app.status("Colors look like #FF8000 or 255,128,0"),
    });
    on!(on_effect_changed, |app| app.apply());
    on!(on_apply, |app| app.apply());
    on!(on_leds_off, |app| app.send(Command::Off));
    on!(on_save_to_hardware, |app| app.save_to_hardware());

    on!(on_calibration_device_changed, |app| app.show_calibration());
    on!(on_calibration_changed, |app| app.calibration_changed());
    on!(on_calibration_released, |app| app.save_config());

    on!(on_preset_selected, |app, name| app.select_preset(&name));
    on!(on_save_preset, |app, name| app.save_preset(&name));
    on!(on_delete_preset, |app| app.delete_preset());
    on!(on_startup_preset_changed, |app, name| {
        app.config.startup_preset = name.to_string();
        app.save_config();
    });

    on!(on_options_changed, |app| app.options_changed());
    on!(on_diagnostics, |app| app.diagnostics());
    on!(on_test_device_changed, |app| app.show_test_device());
    on!(on_run_test, |app| app.run_test());
    on!(on_quit_requested, |app| app.quit());
    window.on_open_link(open_link);
    on!(on_start_at_login_toggled, |app, enabled| {
        if let Err(e) = autostart::set(enabled) {
            app.status(format!("Could not change the autostart entry: {e}"));
            app.window().set_start_at_login(!enabled);
        }
    });

    // Closing the window hides it when a tray icon can bring it back
    {
        let shared = Rc::clone(&app);
        window.window().on_close_requested(move || {
            let mut app = shared.borrow_mut();
            app.remember_size();
            if !(app.config.minimize_to_tray && app.tray.is_some()) {
                app.quit();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    listen_for_second_launch(window.as_weak());

    // -- Initial state --
    let start_hidden = {
        let app = app.borrow();
        app.refresh_presets();
        app.show_calibration();
        app.set_brush([255, 255, 255]);
        app.refresh_save();
        if let Some(name) = app.config.startup_preset().map(str::to_string) {
            app.select_preset(&name);
        }
        app.config.start_minimized && app.tray.is_some()
    };

    #[cfg(debug_assertions)]
    let _snapshot_timer = snapshot_for_development(&window, &app);

    if start_hidden {
        release_hidden_window(&window);
    } else {
        window.show().map_err(fail)?;
    }
    // The tray icon keeps the program alive while no window is open
    slint::run_event_loop_until_quit().map_err(fail)?;

    // The loop can also end without quit(), e.g. the session going away
    app.borrow_mut().quit();
    Ok(())
}

/// Development aid: with `FRUGALRGB_SNAPSHOT=file.ppm` set, a debug build
/// writes a picture of its window to that file and exits. Before that it
/// clicks the positions in `FRUGALRGB_CLICKS="x,y;x,y"` (logical pixels),
/// which makes the wiring between the window and the app checkable.
#[cfg(debug_assertions)]
fn snapshot_for_development(window: &MainWindow, app: &Rc<RefCell<App>>) -> Option<slint::Timer> {
    use slint::platform::{PointerEventButton, WindowEvent};

    let path = std::env::var_os("FRUGALRGB_SNAPSHOT")?;
    let mut clicks: std::collections::VecDeque<(f32, f32)> = std::env::var("FRUGALRGB_CLICKS")
        .unwrap_or_default()
        .split(';')
        .filter_map(|pair| {
            let (x, y) = pair.split_once(',')?;
            Some((x.trim().parse().ok()?, y.trim().parse().ok()?))
        })
        .collect();

    let weak = window.as_weak();
    let shared = Rc::clone(app);
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(400), move || {
        let Some(window) = weak.upgrade() else { return };
        if let Some((x, y)) = clicks.pop_front() {
            let position = slint::LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.window().dispatch_event(WindowEvent::PointerMoved { position });
            window.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            window.window().dispatch_event(WindowEvent::PointerReleased { position, button });
            return;
        }
        match window.window().take_snapshot() {
            Ok(image) => {
                let mut ppm = format!("P6\n{} {}\n255\n", image.width(), image.height()).into_bytes();
                ppm.extend(image.as_slice().iter().flat_map(|p| [p.r, p.g, p.b]));
                if let Err(e) = std::fs::write(&path, ppm) {
                    log::error!("snapshot: {e}");
                }
            }
            Err(e) => log::error!("snapshot: {e}"),
        }
        shared.borrow_mut().quit();
    });
    Some(timer)
}
