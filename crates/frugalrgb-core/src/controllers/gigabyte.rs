//! Gigabyte RGB Fusion 2.0 over USB HID (ITE IT5711 / IT8297 family).
//!
//! Every command is a 64-byte feature report on report ID 0xCC. Each LED has
//! an effect register (0x20-0x27, plus 0x90-0x92 on IT5711); writes take
//! effect when an apply report (0x28) names their bits in its mask.
//!
//! The addressable D_LED headers also take one colour per LED: 0x32 turns
//! their built-in effect off, 0x34 sets how many LEDs they drive, and
//! reports 0x58, 0x59, 0x62 and 0x63 carry the colours, 19 LEDs at a time,
//! in each strip's channel order. Both follow OpenRGB's
//! RGBFusion2USBController. Per-LED colours cannot be stored in flash.

use std::thread::sleep;
use std::time::Duration;

use super::{hex_rows, Controller};
use crate::transport::HidTransport;
use crate::{Correction, Error, LedWrite, Mode, Result, Rgb, Zone, ZoneWrite};

pub const VID: u16 = 0x048D;
pub const PID_IT8297: u16 = 0x8297;
pub const PID_IT8950: u16 = 0x8950;
pub const PID_IT5702: u16 = 0x5702;
pub const PID_IT5711: u16 = 0x5711;
pub const KNOWN_PIDS: [u16; 4] = [PID_IT8297, PID_IT8950, PID_IT5702, PID_IT5711];

/// HID usage the RGB collection is published under.
pub const USAGE_PAGE: u16 = 0xFF89;
pub const USAGE: u16 = 0xCC;

const REPORT_ID: u8 = 0xCC;
const PACKET_SIZE: usize = 64;

const EFFECT_NONE: u8 = 0;
const EFFECT_STATIC: u8 = 1;
const EFFECT_PULSE: u8 = 2;
const EFFECT_BLINKING: u8 = 3;
const EFFECT_COLORCYCLE: u8 = 4;

// Every layout has at least one D_LED header, so every board gets Gradient
const MODES: [Mode; 7] = [
    Mode::Off,
    Mode::Static,
    Mode::Breathing,
    Mode::Strobe,
    Mode::ColorCycle,
    Mode::Rainbow,
    Mode::Gradient,
];

/// An addressable header, by the LED index its zone has in the layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Strip {
    led: u8,
    /// Report that carries its colours.
    report: u8,
    /// Its bit in the 0x32 "built-in effect off" mask.
    effect_bit: u8,
    /// Its place among the six LED counts (0x34) and channel orders.
    slot: usize,
}

const STRIPS: [Strip; 4] = [
    Strip { led: 5, report: 0x58, effect_bit: 0x01, slot: 0 },
    Strip { led: 6, report: 0x59, effect_bit: 0x02, slot: 1 },
    Strip { led: 7, report: 0x62, effect_bit: 0x08, slot: 2 },
    Strip { led: 8, report: 0x63, effect_bit: 0x10, slot: 3 },
];

fn strip(led: u8) -> Option<Strip> {
    STRIPS.into_iter().find(|s| s.led == led)
}

/// Most LEDs a header drives: 1024, but 256 on the IT57xx chips.
const STRIP_MAX_LEDS: u16 = 1024;
const STRIP_MAX_LEDS_57XX: u16 = 256;
/// LEDs per colour report.
const LEDS_PER_REPORT: usize = 19;
/// The board needs this long after the built-in effect is switched.
const EFFECT_SWITCH_PAUSE: Duration = Duration::from_millis(50);

/// The 0x34 code for a header of `leds` LEDs: 32, 64, 256, 512 or 1024.
fn count_code(leds: usize) -> u8 {
    match leds {
        0..=32 => 0,
        33..=64 => 1,
        65..=256 => 2,
        257..=512 => 3,
        _ => 4,
    }
}

/// Where red, green and blue go within an LED's three bytes, from a strip's
/// calibration word. A word that is not a permutation of 0, 1, 2 (unset is
/// 0) leaves the colour in R, G, B order.
fn channel_order(word: u32) -> [usize; 3] {
    let [b, g, r, reserved] = word.to_le_bytes();
    let valid = reserved == 0 && r < 3 && g < 3 && b < 3 && r != g && r != b && g != b;
    if valid {
        [usize::from(r), usize::from(g), usize::from(b)]
    } else {
        [0, 1, 2]
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    bytes.get(at..at + 4).map_or(0, |w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
}

/// LED index and zone name. X870E Aorus Master / Pro / ICE (IT5711).
const LAYOUT_IT5711: &[(u8, &str)] = &[
    (4, "12V RGB Header"),
    (5, "D_LED1"),
    (6, "D_LED2"),
    (7, "D_LED3"),
    (8, "D_LED4"),
    (9, "Logo"),
    (10, "Accent"),
];

/// Older boards on IT8297-class chips (Z390, X570, B550, ...).
const LAYOUT_IT8297: &[(u8, &str)] = &[
    (0, "Back I/O"),
    (1, "CPU Header"),
    (2, "PCIe"),
    (3, "LED C1/C2"),
    (4, "12V RGB Header"),
    (5, "D_LED1"),
    (6, "D_LED2"),
];

fn effect_for(mode: Mode) -> u8 {
    match mode {
        Mode::Off => EFFECT_NONE,
        Mode::Static | Mode::Gradient => EFFECT_STATIC,
        Mode::Breathing => EFFECT_PULSE,
        Mode::Strobe => EFFECT_BLINKING,
        // Rainbow is colour cycle with the random-colour flag set
        Mode::ColorCycle | Mode::Rainbow => EFFECT_COLORCYCLE,
    }
}

/// Effect register of one LED: 0x20-0x27, then 0x90-0x92 on IT5711.
fn register(led: u8) -> u8 {
    match led {
        0..=7 => 0x20 + led,
        8..=10 => 0x90 + (led - 8),
        _ => 0x20,
    }
}

/// Hardware speed step (0-9) to breathing period in ms.
fn breathing_period(speed: u16) -> u16 {
    if speed <= 6 {
        400 + speed * 100
    } else {
        1000 + (speed - 6) * 200
    }
}

fn blinking_period(speed: u16) -> u16 {
    speed * 200 + 700
}

fn colorcycle_period(speed: u16) -> u16 {
    let period = speed * 100 + 300;
    if speed > 8 {
        period + 1300 * (speed - 8)
    } else {
        period
    }
}

/// What the 0x60 info report says about the chip.
struct DeviceInfo {
    product: String,
    firmware: String,
    chip_id: u32,
    /// LED count code of each of the six addressable headers.
    strip_counts: [u8; 6],
    /// Calibration words of D_LED1 and D_LED2.
    calibration: [u32; 2],
}

fn command(dev: &mut dyn HidTransport, a: u8, b: u8, c: u8) -> Result<()> {
    let mut pkt = [0u8; PACKET_SIZE];
    pkt[0] = REPORT_ID;
    pkt[1] = a;
    pkt[2] = b;
    pkt[3] = c;
    dev.send_feature_report(&pkt)
}

fn read_info(dev: &mut dyn HidTransport) -> Result<DeviceInfo> {
    command(dev, 0x60, 0, 0)?;
    let info = dev.get_feature_report(REPORT_ID, PACKET_SIZE)?;

    let product = if info.len() >= 40 {
        info[12..40]
            .iter()
            .take_while(|&&b| b != 0)
            .map(|&b| if b.is_ascii() { b as char } else { char::REPLACEMENT_CHARACTER })
            .collect()
    } else {
        String::new()
    };
    let firmware = if info.len() >= 8 {
        info[4..8].iter().map(u8::to_string).collect::<Vec<_>>().join(".")
    } else {
        String::new()
    };
    let chip_id = if info.len() >= 60 { word(&info, 56) } else { 0 };
    let nibbles = |at: usize| info.get(at).map_or([0, 0], |&b| [b & 0x0F, b >> 4]);
    let [c0, c1] = nibbles(8);
    let [c2, c3] = nibbles(9);
    let [c4, c5] = nibbles(10);
    Ok(DeviceInfo {
        product,
        firmware,
        chip_id,
        strip_counts: [c0, c1, c2, c3, c4, c5],
        calibration: [word(&info, 44), word(&info, 48)],
    })
}

pub struct Gigabyte {
    dev: Box<dyn HidTransport>,
    pid: u16,
    chip_id: u32,
    is_5711: bool,
    /// Whether [`take_over`](Self::take_over) has run.
    taken_over: bool,
    name: String,
    firmware: String,
    zones: Vec<Zone>,
    /// LED index behind each zone; `None` addresses every LED at once.
    leds: Vec<Option<u8>>,
    /// LED count code per addressable header, as last set.
    strip_counts: [u8; 6],
    /// Channel order per addressable header.
    strip_orders: [[usize; 3]; 6],
    /// Headers whose built-in effect is off (0x32 mask): the ones showing
    /// per-LED colours.
    direct: u8,
    mode: Mode,
    speed: u8,
    correction: Correction,
}

impl Gigabyte {
    /// Check that `dev` answers the info request with a product string, the
    /// way the RGB interface of the chip does and its other interfaces don't.
    pub fn responds(dev: &mut dyn HidTransport) -> bool {
        matches!(read_info(dev), Ok(info) if !info.product.is_empty())
    }

    /// Read the controller's identity. Nothing is changed on the device
    /// until the first write, so listing devices leaves the lighting alone.
    pub fn new(mut dev: Box<dyn HidTransport>, pid: u16) -> Result<Self> {
        // IT5702 is an IT8297-class chip: only 0x5711 has the three extra
        // LED registers and the second calibration report
        let is_5711 = pid == PID_IT5711;

        let info = read_info(dev.as_mut())?;
        log::info!(
            "Gigabyte RGB: product={} fw={} chip=0x{:08X}",
            info.product,
            info.firmware,
            info.chip_id
        );

        let mut calibration = [info.calibration[0], info.calibration[1], 0, 0, 0, 0];
        if is_5711 {
            // The calibration of D_LED3, D_LED4 and the two onboard strips
            command(dev.as_mut(), 0x61, 0, 0)?;
            let more = dev.get_feature_report(REPORT_ID, PACKET_SIZE)?;
            for (slot, at) in [(2, 4), (3, 8), (4, 12), (5, 16)] {
                calibration[slot] = word(&more, at);
            }
        }

        let layout = if is_5711 { LAYOUT_IT5711 } else { LAYOUT_IT8297 };
        let max_leds = if matches!(pid, PID_IT5711 | PID_IT5702) { STRIP_MAX_LEDS_57XX } else { STRIP_MAX_LEDS };
        let mut zones = vec![Zone::all(0, "All Zones")];
        let mut leds = vec![None];
        for &(led, zone_name) in layout {
            let mut zone = Zone::new(zones.len() as u8, zone_name);
            if strip(led).is_some() {
                zone = zone.addressable(max_leds);
            }
            zones.push(zone);
            leds.push(Some(led));
        }

        let name = if info.product.is_empty() {
            "Gigabyte RGB Fusion 2.0".to_string()
        } else {
            format!("Gigabyte RGB ({})", info.product)
        };

        Ok(Gigabyte {
            dev,
            pid,
            chip_id: info.chip_id,
            is_5711,
            taken_over: false,
            name,
            firmware: info.firmware,
            zones,
            leds,
            strip_counts: info.strip_counts,
            strip_orders: calibration.map(channel_order),
            direct: 0,
            mode: Mode::Static,
            speed: 3,
            correction: Correction::default(),
        })
    }

    pub fn firmware(&self) -> &str {
        &self.firmware
    }

    /// Before the first write, put the controller in a known state: out of
    /// Lamp Array mode, every effect register cleared, beat mode off.
    fn take_over(&mut self) -> Result<()> {
        if self.taken_over {
            return Ok(());
        }
        let dev = self.dev.as_mut();

        // Leave Lamp Array mode, or Windows 11 Dynamic Lighting overrides us
        command(dev, 0x48, 0x00, 0)?;

        // Reset all effect registers, then fast-apply
        for reg in 0x20..0x28 {
            command(dev, reg, 0, 0)?;
        }
        if self.is_5711 {
            for reg in 0x90..0x93 {
                command(dev, reg, 0, 0)?;
            }
        }
        command(dev, 0x28, 0xFF, if self.is_5711 { 0x07 } else { 0x00 })?;

        // Beat (audio) mode off; built-in effects enabled on all ARGB headers
        command(dev, 0x31, 0x00, 0)?;
        command(dev, 0x32, 0x00, 0)?;

        self.taken_over = true;
        Ok(())
    }

    /// Build the effect report for one LED (or all of them) and return it
    /// with the apply-mask bits it covers.
    fn effect_packet(&self, led: Option<u8>, mode: Mode, color: Rgb) -> ([u8; PACKET_SIZE], u32) {
        let mut pkt = [0u8; PACKET_SIZE];
        pkt[0] = REPORT_ID;

        let mask: u32 = match led {
            None => {
                pkt[1] = 0x20;
                if self.is_5711 {
                    0x07FF
                } else {
                    0xFF
                }
            }
            Some(led) => {
                pkt[1] = register(led);
                1 << led
            }
        };
        pkt[2..6].copy_from_slice(&mask.to_le_bytes());

        let effect = effect_for(mode);
        pkt[11] = effect;
        // Max brightness, capped for breathing because of a hardware quirk
        pkt[12] = if effect == EFFECT_PULSE { 100 } else { 0xFF };

        // Colour as a little-endian 0x00RRGGBB
        let [r, g, b] = color;
        pkt[14] = b;
        pkt[15] = g;
        pkt[16] = r;

        let hw_speed = u16::from(self.speed).saturating_mul(2).min(9);
        match mode {
            Mode::Breathing => pkt[22..24].copy_from_slice(&breathing_period(hw_speed).to_le_bytes()),
            Mode::Strobe => pkt[26..28].copy_from_slice(&blinking_period(hw_speed).to_le_bytes()),
            Mode::ColorCycle | Mode::Rainbow => {
                pkt[22..24].copy_from_slice(&colorcycle_period(hw_speed).to_le_bytes())
            }
            Mode::Off | Mode::Static | Mode::Gradient => {}
        }
        if mode == Mode::Rainbow {
            pkt[30] = 7;
        }

        (pkt, mask)
    }

    /// Send the effect report of each zone, `mode` for lit ones. Returns
    /// the apply-mask bits they cover.
    fn write_effects(&mut self, zones: &[ZoneWrite], mode: Mode) -> Result<u32> {
        let mut touched = 0u32;
        for zw in zones {
            let Some(&led) = self.leds.get(usize::from(zw.zone)) else {
                continue;
            };
            // The effect is per LED, so a dark zone gets the "none" effect
            // and stays dark while its neighbours cycle colours
            let (pkt, mask) = match zw.color {
                Some(color) => self.effect_packet(led, mode, self.correction.apply(color)),
                None => self.effect_packet(led, Mode::Off, [0, 0, 0]),
            };
            self.dev.send_feature_report(&pkt)?;
            touched |= mask;
        }
        Ok(touched)
    }

    /// Commit the effect registers named in `mask`.
    fn apply_effects(&mut self, mask: u32) -> Result<()> {
        let mut pkt = [0u8; PACKET_SIZE];
        pkt[0] = REPORT_ID;
        pkt[1] = 0x28;
        pkt[2..6].copy_from_slice(&mask.to_le_bytes());
        self.dev.send_feature_report(&pkt)
    }

    /// Turn the built-in effect off on the headers in `mask` and back on
    /// on all others.
    fn set_direct(&mut self, mask: u8) -> Result<()> {
        if mask != self.direct {
            command(self.dev.as_mut(), 0x32, mask, 0)?;
            self.direct = mask;
            sleep(EFFECT_SWITCH_PAUSE);
        }
        Ok(())
    }

    /// The colour reports for `colors` on `strip`, 19 LEDs each.
    fn strip_packets(&self, strip: Strip, colors: &[Rgb]) -> Vec<[u8; PACKET_SIZE]> {
        let [r_at, g_at, b_at] = self.strip_orders[strip.slot];
        colors
            .chunks(LEDS_PER_REPORT)
            .enumerate()
            .map(|(index, chunk)| {
                let mut pkt = [0u8; PACKET_SIZE];
                pkt[0] = REPORT_ID;
                pkt[1] = strip.report;
                let offset = (index * LEDS_PER_REPORT * 3) as u16;
                pkt[2..4].copy_from_slice(&offset.to_le_bytes());
                pkt[4] = (chunk.len() * 3) as u8;
                for (i, &color) in chunk.iter().enumerate() {
                    let [r, g, b] = self.correction.apply(color);
                    let at = 5 + 3 * i;
                    pkt[at + r_at] = r;
                    pkt[at + g_at] = g;
                    pkt[at + b_at] = b;
                }
                pkt
            })
            .collect()
    }
}

impl Controller for Gigabyte {
    fn facts(&self) -> Vec<(&'static str, String)> {
        vec![
            ("PID", format!("0x{:04X}", self.pid)),
            ("Firmware", self.firmware.clone()),
            ("Chip ID", format!("0x{:08X}", self.chip_id)),
            ("IT5711 registers", self.is_5711.to_string()),
        ]
    }

    fn dump(&mut self) -> Option<(String, String)> {
        let mut text = String::new();
        let dev = self.dev.as_mut();
        match command(dev, 0x60, 0, 0).and_then(|()| dev.get_feature_report(REPORT_ID, PACKET_SIZE)) {
            Ok(info) => {
                text.push_str(&format!("Device info report ({} bytes)\n{}", info.len(), hex_rows(&info, 0)));
                if info.len() >= 12 {
                    text.push_str(&format!(
                        "  product byte: 0x{:02X}\n  device_num: {}\n  strip_detect: 0x{:02X}\n  \
                         led_count_high: 0x{:02X}\n  led_count_low: 0x{:02X}\n  strip_ctrl_length1: {}\n  \
                         support_cmd_flag: 0x{:02X}\n",
                        info[1], info[2], info[3], info[8], info[9], info[10], info[11]
                    ));
                }
            }
            Err(e) => text.push_str(&format!("Failed to read the device info report: {e}\n")),
        }
        text.push_str(&format!(
            "Addressable headers: LED count codes {:?}, channel orders {:?}, per-LED mask 0x{:02X}\n",
            self.strip_counts, self.strip_orders, self.direct
        ));
        text.push_str("Zone layout\n");
        for (zone, led) in self.zones.iter().zip(&self.leds) {
            let led = led.map_or("all".to_string(), |led| led.to_string());
            text.push_str(&format!("  Zone {}: {} (LED index {led})\n", zone.id, zone.name));
        }
        Some((format!("Gigabyte RGB Fusion 2.0 (PID 0x{:04X})", self.pid), text))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn zones(&self) -> &[Zone] {
        &self.zones
    }

    fn supported_modes(&self) -> &'static [Mode] {
        &MODES
    }

    fn hardware_animates(&self, mode: Mode) -> bool {
        mode.is_animated()
    }

    fn set_correction(&mut self, correction: Correction) {
        self.correction = correction;
    }

    fn set_mode(&mut self, mode: Mode, speed: u8) -> Result<()> {
        self.mode = mode;
        self.speed = speed;
        Ok(())
    }

    fn write_zones(&mut self, zones: &[ZoneWrite]) -> Result<()> {
        self.take_over()?;
        // Headers left showing per-LED colours go back to their effects
        self.set_direct(0)?;
        let touched = self.write_effects(zones, self.mode)?;
        self.apply_effects(touched)
    }

    fn write_leds(&mut self, zones: &[ZoneWrite], leds: &[LedWrite]) -> Result<()> {
        self.take_over()?;
        let strips: Vec<(Strip, &[Rgb])> = leds
            .iter()
            .filter(|lw| self.zones.get(usize::from(lw.zone)).is_some_and(|z| z.leds > 0))
            .filter_map(|lw| {
                let led = (*self.leds.get(usize::from(lw.zone))?)?;
                Some((strip(led)?, lw.leds.as_slice()))
            })
            .collect();

        // Make every header long enough for its colours; never shorten one,
        // which would cut off LEDs its effects light later
        let mut counts = self.strip_counts;
        for (strip, colors) in &strips {
            counts[strip.slot] = counts[strip.slot].max(count_code(colors.len()));
        }
        if counts != self.strip_counts {
            let mut pkt = [0u8; PACKET_SIZE];
            pkt[0] = REPORT_ID;
            pkt[1] = 0x34;
            pkt[2] = (counts[1] << 4) | counts[0];
            pkt[3] = (counts[3] << 4) | counts[2];
            pkt[4] = (counts[5] << 4) | counts[4];
            self.dev.send_feature_report(&pkt)?;
            self.strip_counts = counts;
        }

        self.set_direct(strips.iter().fold(0, |mask, (strip, _)| mask | strip.effect_bit))?;

        // Everything else is lit steadily through its effect register
        let per_led: Vec<u8> = leds.iter().map(|lw| lw.zone).collect();
        let steady: Vec<ZoneWrite> = zones.iter().copied().filter(|zw| !per_led.contains(&zw.zone)).collect();
        let touched = self.write_effects(&steady, Mode::Static)?;

        for (strip, colors) in &strips {
            for pkt in self.strip_packets(*strip, colors) {
                self.dev.send_feature_report(&pkt)?;
            }
        }
        self.apply_effects(touched)
    }

    fn supports_save(&self) -> bool {
        true
    }

    fn save(&mut self) -> Result<()> {
        // Flash holds the effect registers only
        if self.direct != 0 {
            return Err(Error::Unsupported("saving a gradient to hardware"));
        }
        // Enable persistence, then write the current state to flash. Without
        // the 0x5E write the board keeps booting with its old stored colours.
        command(self.dev.as_mut(), 0x47, 0x01, 0)?;
        sleep(Duration::from_millis(20));
        command(self.dev.as_mut(), 0x5E, 0x00, 0)
            .map_err(|e| Error::Io(format!("{}: flash save failed: {e}", self.name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Answers the info (0x60) and calibration (0x61) requests the way a
    /// board does and records every report sent.
    struct FakeChip {
        info: Vec<u8>,
        calibration: Vec<u8>,
        last: u8,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl HidTransport for FakeChip {
        fn write(&mut self, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn read(&mut self, _: usize, _: i32) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
        fn send_feature_report(&mut self, data: &[u8]) -> Result<()> {
            self.last = data[1];
            self.sent.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        fn get_feature_report(&mut self, _: u8, _: usize) -> Result<Vec<u8>> {
            Ok(if self.last == 0x61 { self.calibration.clone() } else { self.info.clone() })
        }
    }

    /// Calibration words as OpenRGB's lookup table encodes them.
    const GRB: [u8; 4] = [0x02, 0x00, 0x01, 0x00];
    const BGR: [u8; 4] = [0x00, 0x01, 0x02, 0x00];

    /// A chip whose D_LED1 is set for 32 LEDs in GRB order, D_LED2 for 64
    /// with no calibration, and (IT5711) D_LED3 in BGR order.
    fn open(pid: u16) -> (Gigabyte, Arc<Mutex<Vec<Vec<u8>>>>) {
        let mut info = vec![0u8; PACKET_SIZE];
        info[0] = REPORT_ID;
        info[8] = 0x10;
        info[12..20].copy_from_slice(b"IT5711-X");
        info[44..48].copy_from_slice(&GRB);
        let mut calibration = vec![0u8; PACKET_SIZE];
        calibration[0] = REPORT_ID;
        calibration[4..8].copy_from_slice(&BGR);

        let sent = Arc::new(Mutex::new(Vec::new()));
        let chip = FakeChip { info, calibration, last: 0, sent: Arc::clone(&sent) };
        let mut gb = Gigabyte::new(Box::new(chip), pid).unwrap();
        gb.take_over().unwrap();
        sent.lock().unwrap().clear();
        (gb, sent)
    }

    fn sent_reports(sent: &Arc<Mutex<Vec<Vec<u8>>>>) -> Vec<Vec<u8>> {
        std::mem::take(&mut *sent.lock().unwrap())
    }

    fn zone(gb: &Gigabyte, name: &str) -> u8 {
        gb.zones().iter().find(|z| z.name == name).unwrap().id
    }

    const RED: Rgb = [200, 10, 0];
    const BLUE: Rgb = [0, 0, 255];

    #[test]
    fn d_led_headers_take_per_led_colours() {
        let (gb, _) = open(PID_IT5711);
        let leds: Vec<(&str, u16)> = gb.zones().iter().map(|z| (z.name.as_str(), z.leds)).collect();
        assert_eq!(
            leds,
            [
                ("All Zones", 0),
                ("12V RGB Header", 0),
                ("D_LED1", 256),
                ("D_LED2", 256),
                ("D_LED3", 256),
                ("D_LED4", 256),
                ("Logo", 0),
                ("Accent", 0),
            ]
        );
        let (gb, _) = open(PID_IT8297);
        let addressable: Vec<(&str, u16)> =
            gb.zones().iter().filter(|z| z.leds > 0).map(|z| (z.name.as_str(), z.leds)).collect();
        assert_eq!(addressable, [("D_LED1", 1024), ("D_LED2", 1024)]);
        assert!(gb.supported_modes().contains(&Mode::Gradient));
    }

    #[test]
    fn a_gradient_goes_out_19_leds_per_report_in_the_strip_order() {
        let (mut gb, sent) = open(PID_IT5711);
        let colors: Vec<Rgb> = (0..40).map(|i| [i, 100 + i, 200 + i]).collect();
        let d_led1 = zone(&gb, "D_LED1");
        let logo = zone(&gb, "Logo");
        gb.write_leds(&[ZoneWrite::lit(logo, BLUE)], &[LedWrite { zone: d_led1, leds: colors.clone() }])
            .unwrap();
        let reports = sent_reports(&sent);
        let commands: Vec<u8> = reports.iter().map(|r| r[1]).collect();
        assert_eq!(commands, [0x34, 0x32, register(9), 0x58, 0x58, 0x58, 0x28]);

        // D_LED1 grows from 32 to 64 LEDs; D_LED2 keeps its 64
        assert_eq!(&reports[0][..5], &[0xCC, 0x34, 0x11, 0x00, 0x00]);
        assert_eq!(&reports[1][..4], &[0xCC, 0x32, 0x01, 0x00]);

        // The logo is lit steadily through its effect register
        let logo_effect = &reports[2];
        assert_eq!((logo_effect[11], logo_effect[14], logo_effect[15], logo_effect[16]), (EFFECT_STATIC, 255, 0, 0));

        // Offsets and lengths count bytes; GRB puts green first
        assert_eq!(&reports[3][..5], &[0xCC, 0x58, 0, 0, 57]);
        assert_eq!(&reports[4][..5], &[0xCC, 0x58, 57, 0, 57]);
        assert_eq!(&reports[5][..5], &[0xCC, 0x58, 114, 0, 6]);
        assert_eq!(&reports[3][5..11], &[100, 0, 200, 101, 1, 201]);
        assert_eq!(&reports[5][5..11], &[138, 38, 238, 139, 39, 239]);
        assert!(reports[5][11..].iter().all(|&b| b == 0));

        assert_eq!(&reports[6][..6], &[0xCC, 0x28, 0x00, 0x02, 0x00, 0x00], "applies the logo");
    }

    #[test]
    fn headers_are_never_shortened_and_unset_calibration_is_rgb() {
        let (mut gb, sent) = open(PID_IT5711);
        let d_led2 = zone(&gb, "D_LED2");
        gb.write_leds(&[], &[LedWrite { zone: d_led2, leds: vec![RED; 10] }]).unwrap();
        let reports = sent_reports(&sent);
        let commands: Vec<u8> = reports.iter().map(|r| r[1]).collect();
        assert_eq!(commands, [0x32, 0x59, 0x28], "no 0x34: 64 already holds 10");
        assert_eq!(reports[0][2], 0x02);
        assert_eq!(&reports[1][..8], &[0xCC, 0x59, 0, 0, 30, 200, 10, 0]);
    }

    #[test]
    fn d_led3_uses_its_own_report_bit_and_calibration() {
        let (mut gb, sent) = open(PID_IT5711);
        let d_led3 = zone(&gb, "D_LED3");
        gb.write_leds(&[], &[LedWrite { zone: d_led3, leds: vec![RED; 2] }]).unwrap();
        let reports = sent_reports(&sent);
        assert_eq!(&reports[0][..3], &[0xCC, 0x32, 0x08]);
        assert_eq!(&reports[1][..11], &[0xCC, 0x62, 0, 0, 6, 0, 10, 200, 0, 10, 200], "BGR");
    }

    #[test]
    fn a_normal_write_hands_the_headers_back_to_their_effects() {
        let (mut gb, sent) = open(PID_IT5711);
        let d_led1 = zone(&gb, "D_LED1");
        let gradient = [LedWrite { zone: d_led1, leds: vec![RED; 8] }];
        gb.write_leds(&[], &gradient).unwrap();
        gb.write_leds(&[], &gradient).unwrap();
        let switches = sent_reports(&sent).iter().filter(|r| r[1] == 0x32).count();
        assert_eq!(switches, 1, "the effect switch is sent once");

        assert!(gb.save().is_err(), "a gradient cannot go to flash");
        gb.set_mode(Mode::Static, 1).unwrap();
        gb.write_zones(&[ZoneWrite::lit(d_led1, BLUE)]).unwrap();
        let reports = sent_reports(&sent);
        assert_eq!(&reports[0][..3], &[0xCC, 0x32, 0x00]);
        assert_eq!(reports[1][1], register(5));
        gb.save().unwrap();
    }
}
