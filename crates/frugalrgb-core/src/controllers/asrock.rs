//! ASRock Polychrome RGB over USB HID (VID 0x26CE).
//!
//! Every command is a 65-byte output report answered by a 64-byte input
//! report. Zones and their LED counts come from config tables on the device.
//!
//! Direct mode (OpenRGB's "Direct", ASRock's Chroma Connect mode 0x0F) puts
//! every zone in mode 0x0F, then streams the LEDs of all zones, packed by
//! their LED counts, in chunks of 18 and then 19 LEDs. OpenRGB marks its
//! own direct mode for these boards as untested.

use super::Controller;
use crate::transport::HidTransport;
use crate::{Correction, Error, LedWrite, Mode, Result, Rgb, Zone, ZoneWrite};

pub const VID: u16 = 0x26CE;
pub const PID: u16 = 0x01A2;

const REPORT_SIZE: usize = 65; // report ID + 64 data bytes

const CMD_SET_ZONE: u8 = 0x10;
const CMD_READ_ZONE: u8 = 0x11;
const CMD_COMMIT: u8 = 0x12;
const CMD_READ_HEADER: u8 = 0x14;
const CMD_WRITE_HEADER: u8 = 0x15;

const CFG_ZONE_AVAIL: u8 = 0x01;
const CFG_LED_COUNT: u8 = 0x02;
const CFG_RGSWAP: u8 = 0x03;

/// LED count that marks a zone as not present.
const ZONE_UNAVAILABLE: u8 = 0x1E;

/// Zone mode that hands the zone to the direct LED stream.
const MODE_DIRECT: u8 = 0x0F;
/// First and following chunks of the direct LED stream.
const CHUNK_FIRST: u8 = 0xE3;
const CHUNK_NEXT: u8 = 0xE4;
/// Room OpenRGB reserves per addressable header in the stream.
const ADDRESSABLE_MAX_LEDS: usize = 100;
/// The addressable headers: ARGB 1, ARGB 2 and Audio/ARGB 3.
const ADDRESSABLE_ZONES: [u8; 3] = [2, 3, 7];
/// Speed runs from 0x00 (fast) to 0xFF (slow).
const SPEED_DEFAULT: u8 = 0xE0;

/// Zone names by hardware zone number, as OpenRGB numbers them.
const ZONE_NAMES: [&str; 8] = [
    "RGB Header 1",
    "RGB Header 2",
    "ARGB Header 1",
    "ARGB Header 2",
    "PCH",
    "IO Cover",
    "PCB",
    "Audio/ARGB3",
];

const MODES: [Mode; 6] = [
    Mode::Off,
    Mode::Static,
    Mode::Breathing,
    Mode::Strobe,
    Mode::ColorCycle,
    Mode::Rainbow,
];

const ADDRESSABLE_MODES: [Mode; 7] = [
    Mode::Off,
    Mode::Static,
    Mode::Breathing,
    Mode::Strobe,
    Mode::ColorCycle,
    Mode::Rainbow,
    Mode::Gradient,
];

fn mode_value(mode: Mode) -> u8 {
    match mode {
        Mode::Off => 0x00,
        Mode::Static | Mode::Gradient => 0x01,
        Mode::Breathing => 0x02,
        Mode::Strobe => 0x03,
        Mode::ColorCycle => 0x04,
        Mode::Rainbow => 0x0E, // 0x05 is "random" on this chip
    }
}

pub struct Asrock {
    dev: Box<dyn HidTransport>,
    zones: Vec<Zone>,
    /// LED count of each zone in `zones`, from the device's config table.
    led_counts: Vec<u8>,
    /// Every zone is in direct mode.
    direct: bool,
    mode: Mode,
    speed: u8,
    correction: Correction,
}

impl Asrock {
    pub fn new(dev: Box<dyn HidTransport>) -> Result<Self> {
        let mut asrock = Asrock {
            dev,
            zones: Vec::new(),
            led_counts: Vec::new(),
            direct: false,
            mode: Mode::Static,
            speed: SPEED_DEFAULT,
            correction: Correction::default(),
        };

        // LED count per zone, then the availability bitmask. The RGSwap
        // table is read in between, as the vendor tool does.
        let led_counts = asrock.read_header(CFG_LED_COUNT)?;
        asrock.read_header(CFG_RGSWAP)?;
        let available = asrock.read_header(CFG_ZONE_AVAIL)?;
        let zone_mask = available.get(0x04).copied().unwrap_or(0xFF);

        for zone in 0..8u8 {
            let count = led_counts.get(0x04 + usize::from(zone)).copied().unwrap_or(ZONE_UNAVAILABLE);
            if count != ZONE_UNAVAILABLE && (zone_mask >> zone) & 1 == 1 {
                let mut entry = Zone::new(zone, ZONE_NAMES[usize::from(zone)]);
                if ADDRESSABLE_ZONES.contains(&zone) && count > 0 {
                    entry = entry.addressable(u16::from(count));
                }
                asrock.zones.push(entry);
                asrock.led_counts.push(count);
                log::debug!("Zone {zone} ({}): {count} LEDs", ZONE_NAMES[usize::from(zone)]);
            }
        }
        log::info!("ASRock Polychrome: {} zone(s) available", asrock.zones.len());

        // Colours are sent in the hardware's native G,R,B order, so the
        // board's own red/green swap has to be off or channels swap twice
        let mut buf = [0u8; REPORT_SIZE];
        buf[0x01] = CMD_WRITE_HEADER;
        buf[0x03] = CFG_RGSWAP;
        asrock.exchange(&buf)?;

        Ok(asrock)
    }

    /// Send a report and wait for the reply. An empty reply is a timeout.
    fn exchange(&mut self, buf: &[u8; REPORT_SIZE]) -> Result<Vec<u8>> {
        self.dev.write(buf)?;
        self.dev.read(64, 1000)
    }

    fn read_header(&mut self, table: u8) -> Result<Vec<u8>> {
        let mut buf = [0u8; REPORT_SIZE];
        buf[0x01] = CMD_READ_HEADER;
        buf[0x03] = table;
        self.exchange(&buf)
    }

    fn write_zone(&mut self, zone: u8, mode: Mode, color: Rgb) -> Result<()> {
        self.write_zone_value(zone, mode_value(mode), color)
    }

    fn write_zone_value(&mut self, zone: u8, mode: u8, [r, g, b]: Rgb) -> Result<()> {
        let mut buf = [0u8; REPORT_SIZE];
        buf[0x01] = CMD_SET_ZONE;
        buf[0x03] = zone;
        buf[0x04] = mode;
        buf[0x05] = g;
        buf[0x06] = r;
        buf[0x07] = b;
        buf[0x08] = self.speed;
        buf[0x09] = 0xFF;
        self.exchange(&buf).map(drop)
    }

    /// The direct LED stream: every zone's LEDs in zone order, G,R,B, then
    /// zeros up to the room OpenRGB sends (100 per addressable header, the
    /// LED count for the others, plus 8).
    fn direct_stream(&self, zones: &[ZoneWrite], leds: &[LedWrite]) -> Vec<u8> {
        let mut frame: Vec<Vec<Rgb>> =
            self.led_counts.iter().map(|&count| vec![[0, 0, 0]; usize::from(count)]).collect();
        for zw in zones {
            if let Some(index) = self.zones.iter().position(|z| z.id == zw.zone) {
                let color = zw.color.map_or([0, 0, 0], |c| self.correction.apply(c));
                frame[index].fill(color);
            }
        }
        for lw in leds {
            if let Some(index) = self.zones.iter().position(|z| z.id == lw.zone) {
                for (slot, &color) in frame[index].iter_mut().zip(&lw.leds) {
                    *slot = self.correction.apply(color);
                }
            }
        }

        let mut stream: Vec<u8> = frame.iter().flatten().flat_map(|&[r, g, b]| [g, r, b]).collect();
        let room: usize = self
            .zones
            .iter()
            .zip(&self.led_counts)
            .map(|(z, &count)| if ADDRESSABLE_ZONES.contains(&z.id) { ADDRESSABLE_MAX_LEDS } else { usize::from(count) })
            .sum();
        stream.resize(stream.len().max((room + 8) * 3), 0);
        stream
    }

    /// Send the stream in chunks: 54 bytes from offset 9 in the first
    /// report, 57 bytes from offset 5 in the rest.
    fn send_stream(&mut self, stream: &[u8]) -> Result<()> {
        let mut rest = stream;
        let mut first = true;
        while !rest.is_empty() {
            let (offset, capacity, chunk) = if first { (9, 54, CHUNK_FIRST) } else { (5, 57, CHUNK_NEXT) };
            let mut buf = [0u8; REPORT_SIZE];
            buf[0x01] = CMD_SET_ZONE;
            buf[0x03] = 0xFF;
            buf[0x04] = chunk;
            if first {
                buf[0x07] = 0xFF;
            }
            buf[0x40] = 0x65;
            let take = capacity.min(rest.len());
            buf[offset..offset + take].copy_from_slice(&rest[..take]);
            self.exchange(&buf)?;
            rest = &rest[take..];
            first = false;
        }
        Ok(())
    }
}

impl Controller for Asrock {
    fn dump(&mut self) -> Option<(String, String)> {
        let head = |reply: Result<Vec<u8>>| match reply {
            Ok(reply) if reply.is_empty() => "no response".to_string(),
            Ok(reply) => reply.iter().take(16).map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "),
            Err(e) => format!("error: {e}"),
        };

        let mut text = String::from("Config tables\n");
        for (table, label) in [(CFG_ZONE_AVAIL, "zone availability"), (CFG_LED_COUNT, "LED count"), (CFG_RGSWAP, "RGSwap")] {
            let reply = self.read_header(table);
            text.push_str(&format!("  0x{table:02X} ({label}): {}\n", head(reply)));
        }
        text.push_str("Zone readback\n");
        for zone in 0..8u8 {
            let mut buf = [0u8; REPORT_SIZE];
            buf[0x01] = CMD_READ_ZONE;
            buf[0x03] = zone;
            let reply = self.exchange(&buf);
            text.push_str(&format!("  Zone {zone}: {}\n", head(reply)));
        }
        Some(("ASRock Polychrome USB".to_string(), text))
    }

    fn name(&self) -> &str {
        "ASRock Polychrome USB"
    }

    fn zones(&self) -> &[Zone] {
        &self.zones
    }

    fn supported_modes(&self) -> &'static [Mode] {
        if self.zones.iter().any(|z| z.leds > 0) {
            &ADDRESSABLE_MODES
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
        self.speed = speed.saturating_mul(51); // 0 -> 0x00, 5 -> 0xFF
        Ok(())
    }

    fn write_leds(&mut self, zones: &[ZoneWrite], leds: &[LedWrite]) -> Result<()> {
        if !self.zones.iter().any(|z| z.leds > 0) {
            return Err(Error::Unsupported("per-LED colours"));
        }
        if !self.direct {
            // RGSwap is already off (see new), as direct mode needs
            let lit: Vec<u8> =
                self.zones.iter().zip(&self.led_counts).filter(|(_, &c)| c > 0).map(|(z, _)| z.id).collect();
            for zone in lit {
                self.write_zone_value(zone, MODE_DIRECT, [0, 0, 0])?;
            }
            self.direct = true;
        }
        let stream = self.direct_stream(zones, leds);
        self.send_stream(&stream)
    }

    fn write_zones(&mut self, zones: &[ZoneWrite]) -> Result<()> {
        // Any other zone mode ends direct mode
        self.direct = false;
        for zw in zones {
            if !self.zones.iter().any(|z| z.id == zw.zone) {
                continue;
            }
            // The mode is per zone, so a dark zone is one in "off" mode
            match zw.color {
                Some(color) => self.write_zone(zw.zone, self.mode, self.correction.apply(color))?,
                None => self.write_zone(zw.zone, Mode::Off, [0, 0, 0])?,
            }
        }
        let mut buf = [0u8; REPORT_SIZE];
        buf[0x01] = CMD_COMMIT;
        self.exchange(&buf).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Answers the config-table reads and records every report written.
    struct FakeBoard {
        led_counts: [u8; 8],
        last: Vec<u8>,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl HidTransport for FakeBoard {
        fn write(&mut self, data: &[u8]) -> Result<()> {
            self.last = data.to_vec();
            self.sent.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        fn read(&mut self, _: usize, _: i32) -> Result<Vec<u8>> {
            let mut reply = vec![0u8; 64];
            if self.last[1] == CMD_READ_HEADER {
                if self.last[3] == CFG_LED_COUNT {
                    reply[4..12].copy_from_slice(&self.led_counts);
                } else if self.last[3] == CFG_ZONE_AVAIL {
                    reply[4] = 0xFF;
                }
            }
            Ok(reply)
        }
        fn send_feature_report(&mut self, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn get_feature_report(&mut self, _: u8, _: usize) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    /// RGB Header 1 with one LED and ARGB Header 1 with 32 (30 is 0x1E, which
    /// means "not present").
    fn open() -> (Asrock, Arc<Mutex<Vec<Vec<u8>>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let led_counts = [1, ZONE_UNAVAILABLE, 32, ZONE_UNAVAILABLE, ZONE_UNAVAILABLE, ZONE_UNAVAILABLE, ZONE_UNAVAILABLE, ZONE_UNAVAILABLE];
        let dev = FakeBoard { led_counts, last: Vec::new(), sent: Arc::clone(&sent) };
        let asrock = Asrock::new(Box::new(dev)).unwrap();
        sent.lock().unwrap().clear();
        (asrock, sent)
    }

    fn take(sent: &Arc<Mutex<Vec<Vec<u8>>>>) -> Vec<Vec<u8>> {
        std::mem::take(&mut *sent.lock().unwrap())
    }

    const RED: Rgb = [255, 0, 0];

    #[test]
    fn argb_headers_take_their_configured_led_count() {
        let (asrock, _) = open();
        let leds: Vec<(u8, u16)> = asrock.zones().iter().map(|z| (z.id, z.leds)).collect();
        assert_eq!(leds, [(0, 0), (2, 32)]);
        assert!(asrock.supported_modes().contains(&Mode::Gradient));
    }

    #[test]
    fn direct_mode_streams_every_zone_in_chunks() {
        let (mut asrock, sent) = open();
        let fans: Vec<Rgb> = (0..32).map(|i| [i, 100 + i, 200]).collect();
        asrock.write_leds(&[ZoneWrite::lit(0, RED)], &[LedWrite { zone: 2, leds: fans.clone() }]).unwrap();
        let reports = take(&sent);

        // Each zone with LEDs is put in mode 0x0F first
        for (report, zone) in reports[..2].iter().zip([0, 2]) {
            assert_eq!(report.len(), REPORT_SIZE);
            assert_eq!(&report[..5], &[0x00, CMD_SET_ZONE, 0x00, zone, MODE_DIRECT]);
        }

        // 1 + 32 LEDs, padded to (1 + 100 + 8) LEDs: 327 bytes in 54 + 5 x 57
        let chunks = &reports[2..];
        assert_eq!(chunks.len(), 6);
        assert_eq!(&chunks[0][..10], &[0x00, CMD_SET_ZONE, 0x00, 0xFF, CHUNK_FIRST, 0, 0, 0xFF, 0, 0]);
        assert_eq!(chunks[0][0x40], 0x65);
        assert_eq!(&chunks[0][9..12], &[0, 255, 0], "RGB header in G,R,B");
        let first_fan = fans[0];
        assert_eq!(&chunks[0][12..15], &[first_fan[1], first_fan[0], first_fan[2]]);
        for chunk in &chunks[1..] {
            assert_eq!(&chunk[..5], &[0x00, CMD_SET_ZONE, 0x00, 0xFF, CHUNK_NEXT]);
            assert_eq!(chunk[0x40], 0x65);
        }

        // The stream, reassembled, is the frame then zeros
        let mut stream: Vec<u8> = chunks[0][9..63].to_vec();
        for chunk in &chunks[1..] {
            stream.extend_from_slice(&chunk[5..62]);
        }
        let mut expected = vec![0, 255, 0];
        expected.extend(fans.iter().flat_map(|&[r, g, b]| [g, r, b]));
        assert_eq!(&stream[..expected.len()], &expected[..]);
        assert!(stream[expected.len()..327].iter().all(|&b| b == 0));
        assert!(reports.iter().all(|r| r[1] != CMD_COMMIT), "direct mode is never committed");
    }

    #[test]
    fn direct_mode_is_entered_once_and_left_by_a_zone_write() {
        let (mut asrock, sent) = open();
        let gradient = [LedWrite { zone: 2, leds: vec![RED; 32] }];
        asrock.write_leds(&[], &gradient).unwrap();
        asrock.write_leds(&[], &gradient).unwrap();
        let modes: Vec<u8> = take(&sent).iter().filter(|r| r[3] != 0xFF).map(|r| r[4]).collect();
        assert_eq!(modes, [MODE_DIRECT, MODE_DIRECT], "zone modes set once");

        asrock.set_mode(Mode::Static, 1).unwrap();
        asrock.write_zones(&[ZoneWrite::lit(2, RED)]).unwrap();
        asrock.write_leds(&[], &gradient).unwrap();
        let zone_modes: Vec<(u8, u8)> =
            take(&sent).iter().filter(|r| r[1] == CMD_SET_ZONE && r[3] != 0xFF).map(|r| (r[3], r[4])).collect();
        assert_eq!(zone_modes, [(2, 0x01), (0, MODE_DIRECT), (2, MODE_DIRECT)]);
    }
}
