//! MSI Mystic Light over USB HID, 185-byte protocol.
//!
//! The whole lighting state is one 185-byte feature report (ID 0x52). It is
//! read once, edited in place per zone, and written back as a whole.
//!
//! Boards with per-LED support also take a direct mode: a 0x52 report that
//! hands the headers to the host, then 0x53 reports with one colour per
//! LED. Only the 0x52 state can be stored in flash, so direct mode lasts
//! until the next 0x52 write or power cycle. Both follow OpenRGB's
//! MSIMotherboard185Controller (itself based on the mystic-why project).

use std::thread::sleep;
use std::time::Duration;

use super::{hex_rows, Controller};
use crate::transport::HidTransport;
use crate::{Correction, Error, LedWrite, Mode, Result, Rgb, Zone, ZoneWrite};

pub const VID: u16 = 0x1462;
pub const REPORT_ID: u8 = 0x52;
pub const PACKET_SIZE: usize = 185;

/// Boards on this protocol publish this HID usage.
pub const USAGE_PAGE: u16 = 0x0001;
pub const USAGE: u16 = 0x00;

const MODE_DISABLE: u8 = 0x00;
const MODE_STATIC: u8 = 0x01;
const MODE_BREATHING: u8 = 0x02;
const MODE_FLASHING: u8 = 0x03;
const MODE_COLOR_SHIFT: u8 = 0x15;
const MODE_RAINBOW: u8 = 0x19;

/// Brightness 0-10; 10 is 100%.
const BRIGHTNESS: u8 = 10;
/// Byte that asks the board to store the state in flash.
const SAVE_FLAG: usize = 184;

/// The per-LED report: ID, four header bytes, then 240 RGB triples.
const LED_REPORT_ID: u8 = 0x53;
const LED_SLOTS: usize = 240;
const LED_PACKET_SIZE: usize = 5 + 3 * LED_SLOTS;
/// Effect value that hands a block to the per-LED reports.
const MODE_DIRECT: u8 = 0x25;
/// While no rainbow header carries more than this many LEDs, one 0x53
/// report holds every LED of the board ("sync" mode in OpenRGB).
const SHARED_RAINBOW_LEDS: usize = 40;
/// Past that, each rainbow header gets a 0x53 report of its own.
const RAINBOW_MAX_LEDS: [u16; 2] = [200, 240];
/// Room the shared report keeps for the JCORSAIR header after the rainbows.
const SHARED_CORSAIR_LEDS: usize = 120;
/// Pause after each header's report, as OpenRGB does.
const HEADER_REPORT_GAP: Duration = Duration::from_millis(13);

/// Every zone block of the state report, for diagnostics.
const STATE_BLOCKS: [(&str, usize); 18] = [
    ("J_RGB_1", 1),
    ("J_PIPE_1", 11),
    ("J_PIPE_2", 21),
    ("J_RAINBOW_1", 31),
    ("J_RAINBOW_2", 42),
    ("J_CORSAIR", 53),
    ("J_CORSAIR_OUT", 64),
    ("ONBOARD", 74),
    ("ONBOARD_1", 84),
    ("ONBOARD_2", 94),
    ("ONBOARD_3", 104),
    ("ONBOARD_4", 114),
    ("ONBOARD_5", 124),
    ("ONBOARD_6", 134),
    ("ONBOARD_7", 144),
    ("ONBOARD_8", 154),
    ("ONBOARD_9", 164),
    ("J_RGB_2", 174),
];

const MODES: [Mode; 6] = [
    Mode::Off,
    Mode::Static,
    Mode::Breathing,
    Mode::Strobe,
    Mode::ColorCycle,
    Mode::Rainbow,
];

const PER_LED_MODES: [Mode; 7] = [
    Mode::Off,
    Mode::Static,
    Mode::Breathing,
    Mode::Strobe,
    Mode::ColorCycle,
    Mode::Rainbow,
    Mode::Gradient,
];

/// A block of the state report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    JRgb1,
    JRgb2,
    JPipe1,
    JPipe2,
    JRainbow1,
    JRainbow2,
    Onboard,
    /// One of the nine individual onboard LEDs, 1-based.
    OnboardLed(u8),
}

impl Slot {
    fn offset(self) -> usize {
        match self {
            Slot::JRgb1 => 1,
            Slot::JPipe1 => 11,
            Slot::JPipe2 => 21,
            Slot::JRainbow1 => 31,
            Slot::JRainbow2 => 42,
            Slot::Onboard => 74,
            Slot::OnboardLed(n) => 74 + 10 * usize::from(n),
            Slot::JRgb2 => 174,
        }
    }

    /// Rainbow headers have an eleventh byte: the LED count.
    fn is_rainbow_header(self) -> bool {
        matches!(self, Slot::JRainbow1 | Slot::JRainbow2)
    }
}

/// What a zone of the device maps to in the state report.
#[derive(Clone, Copy)]
enum Target {
    Everything,
    Onboard,
    Single(Slot),
}

/// A header a board exposes as its own zone card.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Header {
    JRgb1,
    JRgb2,
    JRainbow1,
    JRainbow2,
}

impl Header {
    /// Zone ids stay fixed per header so saved presets keep matching.
    fn zone_id(self) -> u8 {
        match self {
            Header::JRainbow1 => 2,
            Header::JRainbow2 => 3,
            Header::JRgb1 => 4,
            Header::JRgb2 => 5,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Header::JRgb1 => "JRGB1",
            Header::JRgb2 => "JRGB2",
            Header::JRainbow1 => "JRAINBOW1",
            Header::JRainbow2 => "JRAINBOW2",
        }
    }

    fn slot(self) -> Slot {
        match self {
            Header::JRgb1 => Slot::JRgb1,
            Header::JRgb2 => Slot::JRgb2,
            Header::JRainbow1 => Slot::JRainbow1,
            Header::JRainbow2 => Slot::JRainbow2,
        }
    }
}

/// A board this implementation knows the layout of.
pub struct Board {
    pub pid: u16,
    pub name: &'static str,
    pub onboard_leds: u8,
    pub headers: &'static [Header],
    /// Takes the per-LED direct mode. Such boards have no JPIPE LEDs.
    pub per_led: bool,
}

/// Unknown PIDs still work through the "All Zones" card alone. Layouts
/// follow OpenRGB's MSI 185-byte board table.
pub const BOARDS: [Board; 2] = [
    Board {
        pid: 0x7E03,
        name: "MSI MPG Z790I EDGE WIFI",
        onboard_leds: 6,
        headers: &[Header::JRainbow1],
        per_led: true,
    },
    // MS-7D98 covers several B760 boards, among them B760 GAMING PLUS WIFI
    // and PRO B760-P WIFI DDR4
    Board {
        pid: 0x7D98,
        name: "MSI B760 (MS-7D98)",
        onboard_leds: 0,
        headers: &[Header::JRgb1, Header::JRainbow1, Header::JRainbow2],
        per_led: true,
    },
];

pub fn board(pid: u16) -> Option<&'static Board> {
    BOARDS.iter().find(|b| b.pid == pid)
}

/// Speed 0 (fastest) to 5 as the board's 0 = low, 1 = medium, 2 = high.
fn speed_value(speed: u8) -> u8 {
    match speed {
        0 | 1 => 2,
        2 | 3 => 1,
        4 | 5 => 0,
        _ => 1,
    }
}

fn mode_value(mode: Mode) -> u8 {
    match mode {
        Mode::Off => MODE_DISABLE,
        Mode::Static | Mode::Gradient => MODE_STATIC,
        Mode::Breathing => MODE_BREATHING,
        Mode::Strobe => MODE_FLASHING,
        Mode::ColorCycle => MODE_COLOR_SHIFT,
        Mode::Rainbow => MODE_RAINBOW,
    }
}

/// One frame of direct mode, header by header.
struct LedFrame {
    onboard: Vec<Rgb>,
    /// JRGB1, then JRGB2.
    jrgb: [Rgb; 2],
    /// JRAINBOW1, then JRAINBOW2.
    rainbow: [Vec<Rgb>; 2],
}

pub struct Msi {
    dev: Box<dyn HidTransport>,
    pid: u16,
    name: String,
    onboard_leds: u8,
    headers: &'static [Header],
    per_led: bool,
    /// In direct mode: whether one shared report carries every LED.
    direct: Option<bool>,
    state: Vec<u8>,
    zones: Vec<Zone>,
    targets: Vec<Target>,
    mode: Mode,
    speed: u8,
    correction: Correction,
}

impl Msi {
    /// Whether `dev` hands out a state report long enough to be this
    /// protocol. Older boards answer with a shorter one.
    pub fn responds(dev: &mut dyn HidTransport) -> bool {
        matches!(dev.get_feature_report(REPORT_ID, PACKET_SIZE), Ok(state) if state.len() >= 100)
    }

    pub fn new(mut dev: Box<dyn HidTransport>, pid: u16) -> Result<Self> {
        let known = board(pid);
        let name = known.map_or_else(|| format!("MSI Mystic Light (0x{pid:04X})"), |b| b.name.to_string());
        let onboard_leds = known.map_or(0, |b| b.onboard_leds);
        let headers = known.map_or(&[][..], |b| b.headers);
        let per_led = known.is_some_and(|b| b.per_led);

        let state = match dev.get_feature_report(REPORT_ID, PACKET_SIZE) {
            Ok(mut state) => {
                if state.len() < PACKET_SIZE {
                    log::warn!("MSI: got {} bytes (expected {PACKET_SIZE}), padding", state.len());
                    state.resize(PACKET_SIZE, 0);
                }
                state
            }
            Err(e) => {
                log::error!("MSI: failed to read state: {e}");
                let mut blank = vec![0u8; PACKET_SIZE];
                blank[0] = REPORT_ID;
                blank
            }
        };

        let mut zones = Vec::new();
        let mut targets = Vec::new();
        if state[0] == REPORT_ID {
            zones.push(Zone::all(0, "All Zones"));
            targets.push(Target::Everything);
            if onboard_leds > 0 {
                zones.push(Zone::new(1, "Onboard LEDs"));
                targets.push(Target::Onboard);
            }
            for &header in headers {
                let mut zone = Zone::new(header.zone_id(), header.label());
                match header {
                    Header::JRainbow1 if per_led => zone = zone.addressable(RAINBOW_MAX_LEDS[0]),
                    Header::JRainbow2 if per_led => zone = zone.addressable(RAINBOW_MAX_LEDS[1]),
                    _ => {}
                }
                zones.push(zone);
                targets.push(Target::Single(header.slot()));
            }
        }
        log::info!("MSI Mystic Light: {} zone(s) detected", zones.len());

        Ok(Msi {
            dev,
            pid,
            name,
            onboard_leds,
            headers,
            per_led,
            direct: None,
            state,
            zones,
            targets,
            mode: Mode::Static,
            speed: 1,
            correction: Correction::default(),
        })
    }

    /// Write one zone block of the state report.
    fn set_slot(&mut self, slot: Slot, mode: Mode, [r, g, b]: Rgb) {
        let at = slot.offset();
        // Colour-flag bit 7 selects the user colour instead of the rainbow
        let mut color_flags = if mode == Mode::Rainbow { 0x00 } else { 0x80 };
        if slot == Slot::Onboard {
            color_flags |= 0x01; // the individual onboard LEDs follow this one
        }

        self.state[at] = mode_value(mode);
        self.state[at + 1..at + 4].copy_from_slice(&[r, g, b]);
        self.state[at + 4] = ((BRIGHTNESS & 0x1F) << 2) | (self.speed & 0x03);
        self.state[at + 5..at + 8].copy_from_slice(&[r, g, b]); // second colour
        self.state[at + 8] = color_flags;
        self.state[at + 9] = 0x00;
        if slot.is_rainbow_header() {
            self.state[at + 10] = 100;
        }
    }

    fn onboard_slots(&self) -> impl Iterator<Item = Slot> {
        std::iter::once(Slot::Onboard).chain((1..=self.onboard_leds.min(9)).map(Slot::OnboardLed))
    }

    fn set_target(&mut self, target: Target, mode: Mode, color: Rgb) {
        let slots: Vec<Slot> = match target {
            Target::Everything => self
                .onboard_slots()
                .chain([Slot::JRgb1, Slot::JRgb2, Slot::JPipe1, Slot::JPipe2, Slot::JRainbow1, Slot::JRainbow2])
                .collect(),
            Target::Onboard => self.onboard_slots().collect(),
            Target::Single(slot) => vec![slot],
        };
        for slot in slots {
            self.set_slot(slot, mode, color);
        }
    }

    fn send(&mut self, save: bool) -> Result<()> {
        // The full state report also takes the board out of direct mode
        self.direct = None;
        self.state[SAVE_FLAG] = u8::from(save);
        self.dev.send_feature_report(&self.state)
    }

    fn has(&self, header: Header) -> bool {
        self.headers.contains(&header)
    }

    fn jrgb_count(&self) -> usize {
        self.headers.iter().filter(|h| matches!(h, Header::JRgb1 | Header::JRgb2)).count()
    }

    /// The 0x52 report that switches the board to direct mode. `shared`
    /// puts every LED in one 0x53 report; otherwise each rainbow header
    /// takes a report of its own. Values are OpenRGB's.
    fn direct_mode_report(&self, shared: bool) -> Vec<u8> {
        let mut report = vec![0u8; PACKET_SIZE];
        report[0] = REPORT_ID;
        // Every block starts out static and dark, rainbow headers with 100
        // LEDs, JCORSAIR with its fan flags at 40
        for (_, at) in STATE_BLOCKS {
            report[at] = MODE_STATIC;
        }
        report[Slot::JRainbow1.offset() + 10] = 100;
        report[Slot::JRainbow2.offset() + 10] = 100;
        let corsair = 53;
        report[corsair + 4] = 40;

        // Speed-and-brightness and colour flags of each block
        let mut flags = |at: usize, speed_brightness: u8, color: u8| {
            report[at + 4] = speed_brightness;
            report[at + 8] = color;
        };
        flags(Slot::JRgb1.offset(), 0x08, 0x80);
        flags(Slot::JPipe1.offset(), 0x2A, 0x80);
        flags(Slot::JPipe2.offset(), 0x2A, 0x80);
        flags(Slot::JRainbow1.offset(), 0x29, 0x80);
        flags(Slot::JRainbow2.offset(), 0x29, 0x80);
        flags(64, 0x28, 0x80); // JCORSAIR outer LL120
        // The onboard block leads: direct effect, synced with JRGB (bit 7)
        // and with the onboard LEDs and pipes, plus the rainbow headers
        // and JCORSAIR when one report carries them
        let onboard_sync = if shared { 0xBF } else { 0xB1 };
        flags(Slot::Onboard.offset(), 0x29 | 0x80, onboard_sync);
        for n in 1..=9 {
            flags(Slot::OnboardLed(n).offset(), 0x28, 0x80);
        }
        flags(Slot::JRgb2.offset(), 0x2A, 0x80);
        report[Slot::Onboard.offset()] = MODE_DIRECT;

        report[corsair + 4] = 0x29;
        report[corsair + 5] = 0x00;
        report[corsair + 8] = 0x82;
        report[corsair + 10] = 0x78;

        let rainbows = [(Header::JRainbow1, Slot::JRainbow1), (Header::JRainbow2, Slot::JRainbow2)];
        if shared {
            for (_, slot) in rainbows {
                report[slot.offset()] = MODE_STATIC;
                report[slot.offset() + 10] = SHARED_RAINBOW_LEDS as u8;
            }
            report[corsair] = MODE_STATIC;
            report[corsair + 10] = SHARED_CORSAIR_LEDS as u8;
        } else {
            for (index, (header, slot)) in rainbows.into_iter().enumerate() {
                if self.has(header) {
                    report[slot.offset()] = MODE_DIRECT;
                    report[slot.offset() + 10] = RAINBOW_MAX_LEDS[index] as u8;
                } else {
                    report[slot.offset() + 10] = SHARED_RAINBOW_LEDS as u8;
                }
            }
        }
        report
    }

    /// A 0x53 report with `leds` from its first slot on.
    fn led_report(header: [u8; 4], leds: impl IntoIterator<Item = (usize, Rgb)>) -> Vec<u8> {
        let mut report = vec![0u8; LED_PACKET_SIZE];
        report[0] = LED_REPORT_ID;
        report[1..5].copy_from_slice(&header);
        for (slot, [r, g, b]) in leds {
            if slot < LED_SLOTS {
                report[5 + 3 * slot..8 + 3 * slot].copy_from_slice(&[r, g, b]);
            }
        }
        report
    }

    /// The report that carries the onboard LEDs and JRGB headers, and in
    /// shared mode the rainbow headers after them.
    fn shared_report(&self, frame: &LedFrame, shared: bool) -> Vec<u8> {
        let onboard = frame.onboard.iter().copied();
        let jrgb = frame.jrgb.iter().copied().take(self.jrgb_count());
        let mut leds: Vec<Rgb> = onboard.chain(jrgb).collect();
        if shared {
            for rainbow in &frame.rainbow {
                let mut window = rainbow.clone();
                window.resize(SHARED_RAINBOW_LEDS, [0, 0, 0]);
                leds.extend(window);
            }
        }
        Self::led_report([MODE_DIRECT, 0x06, 0x00, 0x00], leds.into_iter().enumerate())
    }

    /// Lay `zones` and then `leds` out header by header.
    fn led_frame(&self, zones: &[ZoneWrite], leds: &[LedWrite], shared: bool) -> LedFrame {
        let rainbow_len = |index: usize| {
            if shared {
                SHARED_RAINBOW_LEDS
            } else {
                usize::from(RAINBOW_MAX_LEDS[index])
            }
        };
        let mut frame = LedFrame {
            onboard: vec![[0, 0, 0]; usize::from(self.onboard_leds)],
            jrgb: [[0, 0, 0]; 2],
            rainbow: [vec![[0, 0, 0]; rainbow_len(0)], vec![[0, 0, 0]; rainbow_len(1)]],
        };
        let fill = |frame: &mut LedFrame, slot: Slot, color: Rgb| match slot {
            Slot::JRgb1 => frame.jrgb[0] = color,
            Slot::JRgb2 => frame.jrgb[1] = color,
            Slot::JRainbow1 => frame.rainbow[0].fill(color),
            Slot::JRainbow2 => frame.rainbow[1].fill(color),
            Slot::Onboard | Slot::OnboardLed(_) => frame.onboard.fill(color),
            Slot::JPipe1 | Slot::JPipe2 => {}
        };

        for zw in zones {
            let Some(index) = self.zones.iter().position(|z| z.id == zw.zone) else {
                continue;
            };
            let color = zw.color.map_or([0, 0, 0], |c| self.correction.apply(c));
            match self.targets[index] {
                Target::Everything => {
                    for slot in [Slot::Onboard, Slot::JRgb1, Slot::JRgb2, Slot::JRainbow1, Slot::JRainbow2] {
                        fill(&mut frame, slot, color);
                    }
                }
                Target::Onboard => fill(&mut frame, Slot::Onboard, color),
                Target::Single(slot) => fill(&mut frame, slot, color),
            }
        }

        for lw in leds {
            let Some(index) = self.zones.iter().position(|z| z.id == lw.zone) else {
                continue;
            };
            let rainbow = match self.targets[index] {
                Target::Single(Slot::JRainbow1) => &mut frame.rainbow[0],
                Target::Single(Slot::JRainbow2) => &mut frame.rainbow[1],
                _ => continue,
            };
            let colors = lw.leds.iter().map(|&c| self.correction.apply(c));
            let len = rainbow.len();
            rainbow.clear();
            rainbow.extend(colors.take(len));
            rainbow.resize(len, [0, 0, 0]);
        }
        frame
    }
}

impl Controller for Msi {
    fn facts(&self) -> Vec<(&'static str, String)> {
        vec![
            ("PID", format!("0x{:04X}", self.pid)),
            ("Onboard LEDs", self.onboard_leds.to_string()),
            ("Per-LED", if self.per_led { "yes" } else { "no" }.to_string()),
        ]
    }

    fn dump(&mut self) -> Option<(String, String)> {
        // The state report as last read or written; nothing is queried
        let state = &self.state;
        let mut text = format!("State report ({} bytes)\n{}", state.len(), hex_rows(state, 0));
        text.push_str("Zone blocks\n");
        for (label, at) in STATE_BLOCKS {
            let Some(block) = state.get(at..at + 9) else {
                continue;
            };
            text.push_str(&format!(
                "  {label:<14} mode=0x{:02X} RGB=({},{},{}) bright={} speed={} flags=0x{:02X}\n",
                block[0],
                block[1],
                block[2],
                block[3],
                (block[4] >> 2) & 0x1F,
                block[4] & 0x03,
                block[8]
            ));
        }
        if let Some(save) = state.get(SAVE_FLAG) {
            text.push_str(&format!("  save flag: {save}\n"));
        }
        text.push_str(&format!(
            "Per-LED: {}, direct mode: {}\n",
            if self.per_led { "supported" } else { "not known for this board" },
            match self.direct {
                None => "off",
                Some(true) => "on (shared report)",
                Some(false) => "on (one report per header)",
            }
        ));
        Some((format!("MSI Mystic Light (PID 0x{:04X})", self.pid), text))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn zones(&self) -> &[Zone] {
        &self.zones
    }

    fn supported_modes(&self) -> &'static [Mode] {
        if self.per_led {
            &PER_LED_MODES
        } else {
            &MODES
        }
    }

    fn hardware_animates(&self, mode: Mode) -> bool {
        mode.is_animated()
    }

    fn set_correction(&mut self, correction: Correction) {
        self.correction = correction;
    }

    fn set_mode(&mut self, mode: Mode, speed: u8) -> Result<()> {
        self.mode = mode;
        self.speed = speed_value(speed);
        Ok(())
    }

    fn write_zones(&mut self, zones: &[ZoneWrite]) -> Result<()> {
        for zw in zones {
            let Some(index) = self.zones.iter().position(|z| z.id == zw.zone) else {
                continue;
            };
            let target = self.targets[index];
            // The mode is per zone, so a dark zone is a disabled one
            match zw.color {
                Some(color) => self.set_target(target, self.mode, self.correction.apply(color)),
                None => self.set_target(target, Mode::Off, [0, 0, 0]),
            }
        }
        self.send(false)
    }

    fn write_leds(&mut self, zones: &[ZoneWrite], leds: &[LedWrite]) -> Result<()> {
        if !self.per_led {
            return Err(Error::Unsupported("per-LED colours"));
        }
        let shared = leds.iter().all(|lw| lw.leds.len() <= SHARED_RAINBOW_LEDS);
        if self.direct != Some(shared) {
            let report = self.direct_mode_report(shared);
            self.dev.send_feature_report(&report)?;
            self.direct = Some(shared);
        }

        let frame = self.led_frame(zones, leds, shared);
        if !shared {
            let headers = [(Header::JRainbow1, 0x00), (Header::JRainbow2, 0x01)];
            for (index, (header, selector)) in headers.into_iter().enumerate() {
                if !self.has(header) {
                    continue;
                }
                let colors = frame.rainbow[index].iter().copied().enumerate();
                let report = Self::led_report([MODE_DIRECT, 0x04, selector, 0x00], colors);
                self.dev.send_feature_report(&report)?;
                sleep(HEADER_REPORT_GAP);
            }
        }
        let report = self.shared_report(&frame, shared);
        self.dev.send_feature_report(&report)
    }

    fn supports_save(&self) -> bool {
        true
    }

    fn save(&mut self) -> Result<()> {
        // Flash holds the 0x52 state only; storing it would also end the
        // direct mode on screen
        if self.direct.is_some() {
            return Err(Error::Unsupported("saving a gradient to hardware"));
        }
        self.send(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Hands out a fixed state report and records what gets sent.
    struct FakeBoard {
        state: Vec<u8>,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl HidTransport for FakeBoard {
        fn write(&mut self, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn read(&mut self, _: usize, _: i32) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
        fn send_feature_report(&mut self, data: &[u8]) -> Result<()> {
            self.sent.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        fn get_feature_report(&mut self, _: u8, _: usize) -> Result<Vec<u8>> {
            Ok(self.state.clone())
        }
    }

    fn open(pid: u16) -> (Msi, Arc<Mutex<Vec<Vec<u8>>>>) {
        let mut state = vec![0u8; PACKET_SIZE];
        state[0] = REPORT_ID;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let dev = FakeBoard { state, sent: Arc::clone(&sent) };
        (Msi::new(Box::new(dev), pid).unwrap(), sent)
    }

    fn zone_names(msi: &Msi) -> Vec<(u8, &str)> {
        msi.zones().iter().map(|z| (z.id, z.name.as_str())).collect()
    }

    #[test]
    fn b760_exposes_its_three_headers() {
        let (msi, _) = open(0x7D98);
        assert_eq!(msi.name(), "MSI B760 (MS-7D98)");
        assert_eq!(zone_names(&msi), [(0, "All Zones"), (4, "JRGB1"), (2, "JRAINBOW1"), (3, "JRAINBOW2")]);
    }

    #[test]
    fn z790i_zones_are_unchanged() {
        let (msi, _) = open(0x7E03);
        assert_eq!(zone_names(&msi), [(0, "All Zones"), (1, "Onboard LEDs"), (2, "JRAINBOW1")]);
    }

    #[test]
    fn a_header_zone_writes_only_its_own_block() {
        let (mut msi, sent) = open(0x7D98);
        msi.write_zones(&[ZoneWrite::lit(3, [10, 20, 30])]).unwrap();
        let report = sent.lock().unwrap().pop().unwrap();

        let at = Slot::JRainbow2.offset();
        assert_eq!(&report[at..at + 4], &[MODE_STATIC, 10, 20, 30]);
        for other in [Slot::JRgb1, Slot::JRainbow1, Slot::Onboard] {
            let o = other.offset();
            assert!(report[o..o + 10].iter().all(|&b| b == 0), "{other:?} was touched");
        }
        assert_eq!(report[SAVE_FLAG], 0);
    }

    fn sent_reports(sent: &Arc<Mutex<Vec<Vec<u8>>>>) -> Vec<Vec<u8>> {
        std::mem::take(&mut *sent.lock().unwrap())
    }

    /// The colour in slot `n` of a 0x53 report.
    fn led(report: &[u8], n: usize) -> Rgb {
        [report[5 + 3 * n], report[6 + 3 * n], report[7 + 3 * n]]
    }

    const RED: Rgb = [255, 0, 0];
    const BLUE: Rgb = [0, 0, 255];

    #[test]
    fn b760_rainbow_headers_take_per_led_colours() {
        let (msi, _) = open(0x7D98);
        let leds: Vec<(&str, u16)> = msi.zones().iter().map(|z| (z.name.as_str(), z.leds)).collect();
        assert_eq!(leds, [("All Zones", 0), ("JRGB1", 0), ("JRAINBOW1", 200), ("JRAINBOW2", 240)]);
        assert!(msi.supported_modes().contains(&Mode::Gradient));
    }

    #[test]
    fn unknown_boards_get_no_direct_mode() {
        let (mut msi, _) = open(0x1234);
        assert!(!msi.supported_modes().contains(&Mode::Gradient));
        assert!(msi.write_leds(&[], &[]).is_err());
    }

    #[test]
    fn short_chains_share_one_led_report() {
        let (mut msi, sent) = open(0x7D98);
        let fans: Vec<Rgb> = (0..32).map(|i| [i, 0, 0]).collect();
        msi.write_leds(&[ZoneWrite::lit(4, BLUE), ZoneWrite::off(3)], &[LedWrite { zone: 2, leds: fans.clone() }])
            .unwrap();
        let reports = sent_reports(&sent);
        assert_eq!(reports.len(), 2);

        // OpenRGB's enable message in sync mode
        let enable = &reports[0];
        assert_eq!(enable.len(), PACKET_SIZE);
        assert_eq!(&enable[74..83], &[0x25, 0, 0, 0, 0xA9, 0, 0, 0, 0xBF], "onboard block leads");
        assert_eq!((enable[31], enable[35], enable[39], enable[41]), (0x01, 0x29, 0x80, 40), "JRAINBOW1");
        assert_eq!((enable[42], enable[46], enable[50], enable[52]), (0x01, 0x29, 0x80, 40), "JRAINBOW2");
        assert_eq!((enable[53], enable[57], enable[61], enable[63]), (0x01, 0x29, 0x82, 120), "JCORSAIR");
        assert_eq!((enable[1], enable[5], enable[9]), (0x01, 0x08, 0x80), "JRGB1");
        assert_eq!(enable[SAVE_FLAG], 0);

        // JRGB1 first (no onboard LEDs, no pipes), then 40 slots per rainbow
        let leds = &reports[1];
        assert_eq!(leds.len(), LED_PACKET_SIZE);
        assert_eq!(&leds[..5], &[0x53, 0x25, 0x06, 0x00, 0x00]);
        assert_eq!(led(leds, 0), BLUE);
        assert_eq!((1..33).map(|n| led(leds, n)).collect::<Vec<_>>(), fans);
        assert!((33..LED_SLOTS).all(|n| led(leds, n) == [0, 0, 0]), "JRAINBOW2 is off");
    }

    #[test]
    fn long_chains_get_a_report_per_header() {
        let (mut msi, sent) = open(0x7D98);
        let fans = vec![RED; 64];
        msi.write_leds(&[ZoneWrite::lit(2, BLUE)], &[LedWrite { zone: 3, leds: fans }]).unwrap();
        let reports = sent_reports(&sent);
        assert_eq!(reports.len(), 4);

        let enable = &reports[0];
        assert_eq!(enable[82], 0xB1, "basic sync only");
        assert_eq!((enable[31], enable[41]), (0x25, 200), "JRAINBOW1 in direct mode");
        assert_eq!((enable[42], enable[52]), (0x25, 240), "JRAINBOW2 in direct mode");

        assert_eq!(&reports[1][..5], &[0x53, 0x25, 0x04, 0x00, 0x00]);
        assert!((0..200).all(|n| led(&reports[1], n) == BLUE), "JRAINBOW1 one colour");
        assert_eq!(&reports[2][..5], &[0x53, 0x25, 0x04, 0x01, 0x00]);
        assert!((0..64).all(|n| led(&reports[2], n) == RED));
        assert!((64..LED_SLOTS).all(|n| led(&reports[2], n) == [0, 0, 0]));
        assert_eq!(&reports[3][..5], &[0x53, 0x25, 0x06, 0x00, 0x00]);
    }

    #[test]
    fn direct_mode_is_entered_once_and_left_by_a_state_write() {
        let (mut msi, sent) = open(0x7D98);
        let gradient = [LedWrite { zone: 2, leds: vec![RED; 8] }];
        msi.write_leds(&[], &gradient).unwrap();
        msi.write_leds(&[], &gradient).unwrap();
        let ids: Vec<u8> = sent_reports(&sent).iter().map(|r| r[0]).collect();
        assert_eq!(ids, [0x52, 0x53, 0x53]);

        assert!(msi.save().is_err(), "a gradient cannot go to flash");
        msi.write_zones(&[ZoneWrite::lit(2, RED)]).unwrap();
        msi.save().unwrap();
        msi.write_leds(&[], &gradient).unwrap();
        let ids: Vec<u8> = sent_reports(&sent).iter().map(|r| r[0]).collect();
        assert_eq!(ids, [0x52, 0x52, 0x52, 0x53]);
    }

    #[test]
    fn the_state_report_is_untouched_by_direct_mode() {
        let (mut msi, sent) = open(0x7D98);
        msi.write_zones(&[ZoneWrite::lit(3, [10, 20, 30])]).unwrap();
        let before = sent_reports(&sent).pop().unwrap();
        msi.write_leds(&[], &[LedWrite { zone: 2, leds: vec![RED; 8] }]).unwrap();
        msi.write_zones(&[ZoneWrite::lit(3, [10, 20, 30])]).unwrap();
        assert_eq!(sent_reports(&sent).pop().unwrap(), before);
    }

    #[test]
    fn a_gradient_cannot_be_saved_where_it_takes_per_led_colours() {
        let (b760, _) = open(0x7D98);
        let saves = crate::DeviceInfo::of(&b760).saves;
        assert!(saves.contains(&Mode::Static) && saves.contains(&Mode::Rainbow));
        assert!(!saves.contains(&Mode::Gradient));

        // Without per-LED zones a gradient is shown as static colours
        let (unknown, _) = open(0x1234);
        assert!(crate::DeviceInfo::of(&unknown).saves.contains(&Mode::Gradient));
    }

    #[test]
    fn z790i_edge_puts_its_onboard_leds_before_the_rainbow_header() {
        let (mut msi, sent) = open(0x7E03);
        msi.write_leds(&[ZoneWrite::lit(1, BLUE)], &[LedWrite { zone: 2, leds: vec![RED; 4] }]).unwrap();
        let leds = sent_reports(&sent).pop().unwrap();
        assert!((0..6).all(|n| led(&leds, n) == BLUE), "six onboard LEDs, no JRGB");
        assert!((6..10).all(|n| led(&leds, n) == RED));
        assert_eq!(led(&leds, 10), [0, 0, 0]);
    }
}
