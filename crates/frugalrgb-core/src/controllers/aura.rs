//! ASUS Aura mainboard RGB over USB HID (VID 0x0B05).
//!
//! Follows OpenRGB's `AuraMainboardController`, used by most ASUS boards
//! from X570/B550 onwards.
//!
//! * The device takes HID *output* reports, not feature reports.
//! * Every packet is 65 bytes and starts with 0xEC, which doubles as the
//!   report ID. The command byte follows it.
//! * Zones are not fixed: onboard LEDs, RGB headers and addressable headers
//!   come from a 60-byte config table the device reports.
//! * Onboard ("fixed") lighting uses the effect (0x35) and effect-colour
//!   (0x36) commands; addressable headers use the direct (0x40) command,
//!   which also carries the per-LED colours of the gradient effect.

use super::{hex_rows, Controller};
use crate::transport::HidTransport;
use crate::{Correction, Error, LedWrite, Mode, Result, Rgb, Zone, ZoneWrite};

pub const VID: u16 = 0x0B05;
/// The controller on recent boards such as the B760M BTF.
pub const KNOWN_PIDS: [u16; 1] = [0x19AF];
/// Reported on older boards but not verified against this implementation.
pub const EXPERIMENTAL_PIDS: [u16; 2] = [0x1939, 0x18F3];

const REPORT_SIZE: usize = 65;
const PREFIX: u8 = 0xEC;

const REQUEST_FIRMWARE: u8 = 0x82;
const REQUEST_CONFIG: u8 = 0xB0;
const REPLY_FIRMWARE: u8 = 0x02;
const REPLY_CONFIG: u8 = 0x30;

const CMD_EFFECT: u8 = 0x35;
const CMD_EFFECT_COLOR: u8 = 0x36;
const CMD_COMMIT: u8 = 0x3F;
const CMD_DIRECT: u8 = 0x40;
const GEN1_HANDSHAKE: [u8; 4] = [0x52, 0x53, 0x00, 0x01];

const MODE_OFF: u8 = 0x00;
const MODE_STATIC: u8 = 0x01;
const MODE_DIRECT: u8 = 0xFF;

const LEDS_PER_PACKET: usize = 0x14;
/// Direct-packet flag on the last packet of a strip: show the colours.
const DIRECT_APPLY: u8 = 0x80;
/// Direct-packet flag: the offset byte counts from LED 256.
const DIRECT_OFFSET_HIGH: u8 = 0x10;
/// Longest strip an addressable header takes, as in OpenRGB.
const MAX_ADDRESSABLE_LEDS: u16 = 500;
/// Effect-colour packets carry a 16-bit LED mask.
const MAX_ONBOARD_LEDS: usize = 16;
/// Addressable headers don't report their strip length. Fill this many
/// LEDs; those beyond the physical strip are ignored.
const DEFAULT_ADDRESSABLE_LEDS: usize = 60;

const MODES: [Mode; 6] = [
    Mode::Off,
    Mode::Static,
    Mode::Breathing,
    Mode::Strobe,
    Mode::ColorCycle,
    Mode::Rainbow,
];

/// With an addressable header the gradient effect is on offer as well.
const PER_LED_MODES: [Mode; 7] = [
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
        Mode::Off => MODE_OFF,
        Mode::Static | Mode::Gradient => MODE_STATIC,
        Mode::Breathing => 0x02,
        Mode::Strobe => 0x03,
        Mode::ColorCycle => 0x04,
        Mode::Rainbow => 0x05,
    }
}

/// Breathing and strobe are colour effects the firmware can only run on the
/// onboard LEDs, not on addressable headers (OpenRGB has the same limit), so
/// they are streamed as direct-mode frames by the software loop instead.
fn software_animated(mode: Mode) -> bool {
    matches!(mode, Mode::Breathing | Mode::Strobe)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Fixed,
    Addressable,
}

/// One lighting channel from the config table.
struct Channel {
    kind: Kind,
    /// Channel number in effect packets.
    effect: u8,
    /// Device number in direct packets.
    direct: u8,
    /// LEDs a solid colour covers. On addressable headers this grows to
    /// the longest gradient shown, so a later colour covers all of it.
    num_leds: usize,
    start_led: usize,
}

/// Colours by channel index, in the order the channels were first written.
#[derive(Default)]
struct ChannelColors(Vec<(usize, Rgb)>);

impl ChannelColors {
    fn set(&mut self, channel: usize, color: Rgb) {
        match self.0.iter_mut().find(|(c, _)| *c == channel) {
            Some(entry) => entry.1 = color,
            None => self.0.push((channel, color)),
        }
    }
}

pub struct Aura {
    dev: Box<dyn HidTransport>,
    pid: u16,
    name: String,
    firmware: String,
    config_ok: bool,
    channels: Vec<Channel>,
    zones: Vec<Zone>,
    mode: Mode,
    correction: Correction,
    pending: ChannelColors,
    /// Last colours committed to the device, for saving to hardware.
    applied: ChannelColors,
    /// Whether the channels are already in direct mode for the software
    /// effect running now, so that frames only need to stream LED data.
    direct_armed: bool,
    /// A gradient is on the headers. It lives only in direct mode, so it
    /// cannot be saved.
    gradient_shown: bool,
}

impl Aura {
    pub fn new(dev: Box<dyn HidTransport>, pid: u16, product: &str) -> Result<Self> {
        let product = product.trim();
        let name = if product.is_empty() {
            format!("ASUS Aura USB (0x{pid:04X})")
        } else {
            format!("ASUS Aura USB ({product})")
        };

        let mut aura = Aura {
            dev,
            pid,
            name,
            firmware: String::new(),
            config_ok: false,
            channels: Vec::new(),
            zones: Vec::new(),
            mode: Mode::Static,
            correction: Correction::default(),
            pending: ChannelColors::default(),
            applied: ChannelColors::default(),
            direct_armed: false,
            gradient_shown: false,
        };

        aura.firmware = aura.read_firmware()?;
        let config = aura.read_config_table(pid)?;
        aura.config_ok = config.is_some();
        aura.build_channels(config.as_deref());
        aura.write(&GEN1_HANDSHAKE)?;

        // Zone 0 is the all-zones master; zones 1..N map to channels
        aura.zones.push(Zone::all(0, "All Zones"));
        let mut header = 0;
        for (i, channel) in aura.channels.iter().enumerate() {
            let zone_name = match channel.kind {
                Kind::Fixed => "Onboard RGB".to_string(),
                Kind::Addressable => {
                    header += 1;
                    format!("Addressable Header {header}")
                }
            };
            let zone = Zone::new(i as u8 + 1, zone_name);
            aura.zones.push(match channel.kind {
                Kind::Fixed => zone,
                Kind::Addressable => zone.addressable(MAX_ADDRESSABLE_LEDS),
            });
        }
        Ok(aura)
    }

    pub fn firmware(&self) -> &str {
        &self.firmware
    }

    /// False when the device did not report its config table and a single
    /// onboard zone was assumed. Another interface may do better.
    pub fn config_ok(&self) -> bool {
        self.config_ok
    }

    // -- Low-level HID --

    /// Send a 65-byte output report: 0xEC, then `data`, zero padded.
    fn write(&mut self, data: &[u8]) -> Result<()> {
        let mut packet = [0u8; REPORT_SIZE];
        packet[0] = PREFIX;
        let n = data.len().min(REPORT_SIZE - 1);
        packet[1..1 + n].copy_from_slice(&data[..n]);
        self.dev.write(&packet)
    }

    /// Send a request and return up to `length` payload bytes of the reply.
    ///
    /// The reply is `[0xEC, reply_id, ...]` with the payload `data_offset`
    /// bytes after the reply id. Some backends strip the leading report ID,
    /// so the reply id is looked for at index 1, then 0.
    fn query(&mut self, request: u8, reply_id: u8, data_offset: usize, length: usize) -> Result<Option<Vec<u8>>> {
        self.write(&[request])?;
        let resp = match self.dev.read(REPORT_SIZE, 1000) {
            Ok(resp) => resp,
            Err(e) => {
                log::debug!("ASUS Aura read failed (request 0x{request:02X}): {e}");
                return Ok(None);
            }
        };
        for idx in [1, 0] {
            if resp.get(idx) == Some(&reply_id) {
                let start = (idx + data_offset).min(resp.len());
                let end = (start + length).min(resp.len());
                return Ok(Some(resp[start..end].to_vec()));
            }
        }
        if !resp.is_empty() {
            log::debug!("ASUS Aura unexpected reply for request 0x{request:02X}");
        }
        Ok(None)
    }

    fn read_firmware(&mut self) -> Result<String> {
        let payload = self.query(REQUEST_FIRMWARE, REPLY_FIRMWARE, 1, 16)?.unwrap_or_default();
        let text: String = payload
            .iter()
            .take_while(|&&b| b != 0)
            .map(|&b| if b.is_ascii() { b as char } else { char::REPLACEMENT_CHARACTER })
            .collect();
        let text = text.trim();
        Ok(if text.is_empty() { "unknown".to_string() } else { text.to_string() })
    }

    fn read_config_table(&mut self, pid: u16) -> Result<Option<Vec<u8>>> {
        match self.query(REQUEST_CONFIG, REPLY_CONFIG, 3, 60)? {
            Some(config) if config.len() >= 0x1E => Ok(Some(config)),
            _ => {
                log::warn!(
                    "ASUS Aura: could not read config table (PID=0x{pid:04X}), falling back to \
                     a single onboard zone. Is Armoury Crate / ASUS LightingService still running?"
                );
                Ok(None)
            }
        }
    }

    /// Derive the channels from the config table: byte 0x1B is the number
    /// of onboard LEDs, 0x1D the RGB headers among them, 0x02 the number of
    /// addressable headers.
    fn build_channels(&mut self, config: Option<&[u8]>) {
        let fallback = || Channel { kind: Kind::Fixed, effect: 0, direct: 0x04, num_leds: 1, start_led: 0 };
        let Some(config) = config else {
            self.channels.push(fallback());
            return;
        };

        let onboard_leds = usize::from(config[0x1B]);
        let rgb_headers = if onboard_leds < usize::from(config[0x1D]) { 0 } else { config[0x1D] };
        let addressable = config[0x02];

        let mut effect = 0u8;
        if onboard_leds > 0 {
            self.channels.push(Channel {
                kind: Kind::Fixed,
                effect,
                direct: 0x04,
                num_leds: onboard_leds,
                start_led: 0,
            });
            effect += 1;
        }
        for header in 0..addressable {
            self.channels.push(Channel {
                kind: Kind::Addressable,
                effect,
                direct: header,
                num_leds: DEFAULT_ADDRESSABLE_LEDS,
                start_led: 0,
            });
            effect = effect.wrapping_add(1);
        }
        if self.channels.is_empty() {
            self.channels.push(fallback());
        }
        log::info!(
            "ASUS Aura: {onboard_leds} onboard LED(s), {rgb_headers} RGB header(s), \
             {addressable} addressable header(s)"
        );
    }

    // -- Packet builders --

    fn send_effect(&mut self, channel: u8, mode: u8, shutdown: bool) -> Result<()> {
        self.write(&[CMD_EFFECT, channel, 0x00, u8::from(shutdown), mode])
    }

    fn send_color(&mut self, start_led: usize, count: usize, color: Rgb, shutdown: bool) -> Result<()> {
        let count = count.min(MAX_ONBOARD_LEDS.saturating_sub(start_led));
        if count == 0 {
            return Ok(());
        }
        let mask = ((1u32 << count) - 1) << start_led;
        let mut packet = vec![CMD_EFFECT_COLOR, (mask >> 8) as u8, mask as u8, u8::from(shutdown)];
        packet.resize(packet.len() + 3 * start_led, 0x00);
        for _ in 0..count {
            packet.extend_from_slice(&color);
        }
        self.write(&packet)
    }

    /// Paint `count` LEDs of one direct device in one colour.
    fn send_direct(&mut self, device: u8, color: Rgb, count: usize) -> Result<()> {
        self.send_direct_leds(device, &vec![color; count])
    }

    /// Paint the LEDs of one direct device from the first on, 20 per
    /// packet. The last packet carries the apply flag; past LED 255 the
    /// offset counts from 256 and says so with a flag.
    fn send_direct_leds(&mut self, device: u8, leds: &[Rgb]) -> Result<()> {
        let chunks: Vec<&[Rgb]> = leds.chunks(LEDS_PER_PACKET).collect();
        for (index, chunk) in chunks.iter().enumerate() {
            let start = index * LEDS_PER_PACKET;
            let mut command = device;
            if start > 0xFF {
                command |= DIRECT_OFFSET_HIGH;
            }
            if index + 1 == chunks.len() {
                command |= DIRECT_APPLY;
            }
            let mut packet = vec![CMD_DIRECT, command, (start & 0xFF) as u8, chunk.len() as u8];
            packet.extend(chunk.iter().flatten());
            self.write(&packet)?;
        }
        Ok(())
    }

    fn send_commit(&mut self) -> Result<()> {
        self.write(&[CMD_COMMIT, 0x55])
    }

    /// Paint one frame on the given channels in direct mode. The direct-mode
    /// handshake goes out once per effect; later frames only stream LEDs.
    fn render_direct(&mut self, colors: &[(usize, Rgb)]) -> Result<()> {
        if !self.direct_armed {
            for &(idx, _) in colors {
                let effect = self.channels[idx].effect;
                self.send_effect(effect, MODE_DIRECT, false)?;
            }
            self.direct_armed = true;
        }
        for &(idx, color) in colors {
            let (direct, num_leds) = (self.channels[idx].direct, self.channels[idx].num_leds);
            self.send_direct(direct, color, num_leds)?;
        }
        Ok(())
    }

    fn apply_channels(&mut self, colors: &[(usize, Rgb)], mode: u8, shutdown: bool) -> Result<()> {
        for &(idx, color) in colors {
            let ch = &self.channels[idx];
            let (kind, effect, direct, num_leds, start_led) =
                (ch.kind, ch.effect, ch.direct, ch.num_leds, ch.start_led);
            match kind {
                Kind::Fixed => {
                    self.send_effect(effect, mode, shutdown)?;
                    if mode != MODE_OFF {
                        self.send_color(start_led, num_leds, color, shutdown)?;
                    }
                }
                // A solid colour goes out through direct per-LED control
                Kind::Addressable if mode == MODE_OFF || mode == MODE_STATIC => {
                    self.send_effect(effect, MODE_DIRECT, shutdown)?;
                    let fill = if mode == MODE_OFF { [0, 0, 0] } else { color };
                    self.send_direct(direct, fill, num_leds)?;
                }
                // Anything else the hardware animates along the strip
                Kind::Addressable => self.send_effect(effect, mode, shutdown)?,
            }
        }
        Ok(())
    }
}

impl Controller for Aura {
    fn facts(&self) -> Vec<(&'static str, String)> {
        let onboard: usize = self.channels.iter().filter(|c| c.kind == Kind::Fixed).map(|c| c.num_leds).sum();
        let headers = self.channels.iter().filter(|c| c.kind == Kind::Addressable).count();
        vec![
            ("PID", format!("0x{:04X}", self.pid)),
            ("Firmware", self.firmware.clone()),
            ("Config table read", if self.config_ok { "yes" } else { "no" }.to_string()),
            ("Onboard LEDs", onboard.to_string()),
            ("Addressable headers", headers.to_string()),
        ]
    }

    fn dump(&mut self) -> Option<(String, String)> {
        let mut text = String::from("Channels\n");
        for (i, channel) in self.channels.iter().enumerate() {
            let kind = match channel.kind {
                Kind::Fixed => "fixed",
                Kind::Addressable => "addressable",
            };
            text.push_str(&format!(
                "  [{i}] type={kind} effect_ch={} direct_ch={} num_leds={}\n",
                channel.effect, channel.direct, channel.num_leds
            ));
        }
        match self.query(REQUEST_CONFIG, REPLY_CONFIG, 3, 60) {
            Ok(Some(config)) => text.push_str(&format!("Config table ({} bytes)\n{}", config.len(), hex_rows(&config, 0))),
            Ok(None) => text.push_str("Config table: the device did not answer\n"),
            Err(e) => text.push_str(&format!("Config table: {e}\n")),
        }
        Some((format!("ASUS Aura USB (PID 0x{:04X})", self.pid), text))
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn zones(&self) -> &[Zone] {
        &self.zones
    }

    fn supported_modes(&self) -> &'static [Mode] {
        if self.channels.iter().any(|c| c.kind == Kind::Addressable) {
            &PER_LED_MODES
        } else {
            &MODES
        }
    }

    fn hardware_animates(&self, mode: Mode) -> bool {
        matches!(mode, Mode::ColorCycle | Mode::Rainbow)
    }

    fn set_correction(&mut self, correction: Correction) {
        self.correction = correction;
    }

    fn set_mode(&mut self, mode: Mode, _speed: u8) -> Result<()> {
        // Aura effects carry no speed. A mode change re-arms the direct
        // handshake.
        if mode != self.mode {
            self.direct_armed = false;
        }
        self.mode = mode;
        Ok(())
    }

    fn write_zones(&mut self, zones: &[ZoneWrite]) -> Result<()> {
        for zw in zones {
            // The effect is shared, so a dark zone is a black one
            let color = self.correction.apply(zw.color.unwrap_or([0, 0, 0]));
            match usize::from(zw.zone) {
                0 => (0..self.channels.len()).for_each(|idx| self.pending.set(idx, color)),
                zone if zone <= self.channels.len() => self.pending.set(zone - 1, color),
                _ => {}
            }
        }
        if self.pending.0.is_empty() {
            return Ok(());
        }

        let colors = std::mem::take(&mut self.pending.0);
        self.gradient_shown = false;
        if software_animated(self.mode) {
            // One frame of a software effect. No commit: that is a flash
            // write and must not run thirty times a second.
            self.render_direct(&colors)?;
        } else {
            self.direct_armed = false;
            self.apply_channels(&colors, mode_value(self.mode), false)?;
            self.send_commit()?;
        }
        for (idx, color) in colors {
            self.applied.set(idx, color);
        }
        Ok(())
    }

    /// Steady zones go out as in static mode; each gradient header is put in
    /// direct mode and gets its LEDs. One commit ends the write.
    fn write_leds(&mut self, zones: &[ZoneWrite], leds: &[LedWrite]) -> Result<()> {
        let mut steady = ChannelColors::default();
        for zw in zones {
            let color = self.correction.apply(zw.color.unwrap_or([0, 0, 0]));
            match usize::from(zw.zone) {
                0 => (0..self.channels.len()).for_each(|idx| steady.set(idx, color)),
                zone if zone <= self.channels.len() => steady.set(zone - 1, color),
                _ => {}
            }
        }

        let mut strips: Vec<(usize, Vec<Rgb>)> = Vec::new();
        for lw in leds {
            let Some(idx) = usize::from(lw.zone).checked_sub(1) else { continue };
            if self.channels.get(idx).is_none_or(|c| c.kind != Kind::Addressable) {
                continue;
            }
            let mut colors: Vec<Rgb> = lw
                .leds
                .iter()
                .take(usize::from(MAX_ADDRESSABLE_LEDS))
                .map(|&c| self.correction.apply(c))
                .collect();
            // LEDs a solid colour lit before go dark rather than keep it
            colors.resize(colors.len().max(self.channels[idx].num_leds), [0, 0, 0]);
            steady.0.retain(|(channel, _)| *channel != idx);
            strips.push((idx, colors));
        }

        self.pending.0.clear();
        self.direct_armed = false;
        self.apply_channels(&steady.0, MODE_STATIC, false)?;
        for (idx, colors) in &strips {
            let (effect, direct) = (self.channels[*idx].effect, self.channels[*idx].direct);
            self.send_effect(effect, MODE_DIRECT, false)?;
            self.send_direct_leds(direct, colors)?;
            self.channels[*idx].num_leds = colors.len();
        }
        self.send_commit()?;
        for (idx, color) in steady.0 {
            self.applied.set(idx, color);
        }
        self.gradient_shown = !strips.is_empty();
        Ok(())
    }

    fn supports_save(&self) -> bool {
        true
    }

    /// Store the last applied colours as the boot effect. A software effect
    /// cannot live in the device, so its colour is stored as static. A
    /// gradient cannot either, and storing anything would end it.
    fn save(&mut self) -> Result<()> {
        if self.gradient_shown {
            return Err(Error::Unsupported("saving a gradient to hardware"));
        }
        let mode = if software_animated(self.mode) { Mode::Static } else { self.mode };
        let colors = self.applied.0.clone();
        if colors.is_empty() {
            return Ok(());
        }
        self.direct_armed = false;
        self.apply_channels(&colors, mode_value(mode), true)?;
        self.send_commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// Answers the firmware and config requests, records every report sent.
    struct FakeBoard {
        replies: VecDeque<Vec<u8>>,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl HidTransport for FakeBoard {
        fn write(&mut self, data: &[u8]) -> Result<()> {
            self.sent.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        fn read(&mut self, _: usize, _: i32) -> Result<Vec<u8>> {
            Ok(self.replies.pop_front().unwrap_or_default())
        }
        fn send_feature_report(&mut self, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn get_feature_report(&mut self, _: u8, _: usize) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    const BLUE: Rgb = [0, 0, 255];

    /// A board with three onboard LEDs and two addressable headers.
    fn open() -> (Aura, Arc<Mutex<Vec<Vec<u8>>>>) {
        let mut firmware = vec![PREFIX, REPLY_FIRMWARE];
        firmware.extend(b"AULA3-AR32-0207");
        let mut config = vec![PREFIX, REPLY_CONFIG, 0, 0];
        let mut table = [0u8; 60];
        table[0x02] = 2;
        table[0x1B] = 3;
        config.extend(table);
        let sent = Arc::new(Mutex::new(Vec::new()));
        let dev = FakeBoard { replies: VecDeque::from([firmware, config]), sent: Arc::clone(&sent) };
        let aura = Aura::new(Box::new(dev), 0x19AF, "AURA LED Controller").unwrap();
        sent.lock().unwrap().clear();
        (aura, sent)
    }

    fn take(sent: &Arc<Mutex<Vec<Vec<u8>>>>) -> Vec<Vec<u8>> {
        std::mem::take(&mut *sent.lock().unwrap())
    }

    /// The command bytes of a report, after the 0xEC prefix.
    fn head(report: &[u8], n: usize) -> &[u8] {
        &report[1..1 + n]
    }

    fn rainbow(n: usize) -> Vec<Rgb> {
        (0..n).map(|i| [i as u8, 255 - i as u8, 7]).collect()
    }

    #[test]
    fn addressable_headers_take_per_led_colours() {
        let (aura, _) = open();
        let leds: Vec<(&str, u16)> = aura.zones().iter().map(|z| (z.name.as_str(), z.leds)).collect();
        assert_eq!(
            leds,
            [("All Zones", 0), ("Onboard RGB", 0), ("Addressable Header 1", 500), ("Addressable Header 2", 500)]
        );
        assert!(aura.supported_modes().contains(&Mode::Gradient));
    }

    #[test]
    fn a_gradient_goes_out_as_direct_frames_next_to_static_zones() {
        let (mut aura, sent) = open();
        let strip = rainbow(25);
        aura.write_leds(&[ZoneWrite::lit(1, BLUE), ZoneWrite::off(3)], &[LedWrite { zone: 2, leds: strip.clone() }])
            .unwrap();
        let reports = take(&sent);
        assert!(reports.iter().all(|r| r.len() == REPORT_SIZE && r[0] == PREFIX));

        // Onboard LEDs: static effect, then the colour of LEDs 0-2
        assert_eq!(head(&reports[0], 5), &[CMD_EFFECT, 0, 0, 0, MODE_STATIC]);
        assert_eq!(head(&reports[1], 13), &[CMD_EFFECT_COLOR, 0x00, 0x07, 0, 0, 0, 255, 0, 0, 255, 0, 0, 255]);
        // Header 2 is dark: direct mode, 60 black LEDs in three packets
        assert_eq!(head(&reports[2], 5), &[CMD_EFFECT, 2, 0, 0, MODE_DIRECT]);
        assert_eq!(head(&reports[3], 4), &[CMD_DIRECT, 0x01, 0, 20]);
        assert_eq!(head(&reports[5], 4), &[CMD_DIRECT, 0x81, 40, 20]);
        assert!(reports[3][5..65].iter().all(|&b| b == 0));
        // Header 1: direct mode, the 25 gradient LEDs padded to 60
        assert_eq!(head(&reports[6], 5), &[CMD_EFFECT, 1, 0, 0, MODE_DIRECT]);
        assert_eq!(head(&reports[7], 4), &[CMD_DIRECT, 0x00, 0, 20]);
        let first: Vec<u8> = strip[..20].iter().flatten().copied().collect();
        assert_eq!(&reports[7][5..65], &first[..]);
        assert_eq!(head(&reports[8], 4), &[CMD_DIRECT, 0x00, 20, 20]);
        let rest: Vec<u8> = strip[20..].iter().flatten().copied().collect();
        assert_eq!(&reports[8][5..20], &rest[..]);
        assert!(reports[8][20..65].iter().all(|&b| b == 0));
        assert_eq!(head(&reports[9], 4), &[CMD_DIRECT, 0x80, 40, 20]);
        assert_eq!(head(&reports[10], 2), &[CMD_COMMIT, 0x55]);
        assert_eq!(reports.len(), 11);
    }

    #[test]
    fn strips_past_led_255_set_the_offset_flag() {
        let (mut aura, sent) = open();
        aura.write_leds(&[], &[LedWrite { zone: 3, leds: rainbow(300) }]).unwrap();
        let direct: Vec<Vec<u8>> = take(&sent).into_iter().filter(|r| r[1] == CMD_DIRECT).collect();
        assert_eq!(direct.len(), 15);
        // As OpenRGB: offsets 0-240 plain, then 260 and 280 as 4 and 24
        assert_eq!(head(&direct[12], 4), &[CMD_DIRECT, 0x01, 240, 20]);
        assert_eq!(head(&direct[13], 4), &[CMD_DIRECT, 0x11, 4, 20]);
        assert_eq!(head(&direct[14], 4), &[CMD_DIRECT, 0x91, 24, 20]);
        assert_eq!(&direct[14][5..8], &[24, 255 - 24, 7], "first LED of the last packet is LED 280");
    }

    #[test]
    fn a_gradient_cannot_be_saved_and_a_later_colour_covers_it() {
        let (mut aura, sent) = open();
        aura.write_leds(&[], &[LedWrite { zone: 2, leds: rainbow(100) }]).unwrap();
        assert!(aura.save().is_err(), "a gradient cannot go to flash");

        aura.set_mode(Mode::Static, 1).unwrap();
        take(&sent);
        aura.write_zones(&[ZoneWrite::lit(2, BLUE)]).unwrap();
        let reports = take(&sent);
        assert_eq!(head(&reports[0], 5), &[CMD_EFFECT, 1, 0, 0, MODE_DIRECT]);
        let direct: Vec<&Vec<u8>> = reports.iter().filter(|r| r[1] == CMD_DIRECT).collect();
        assert_eq!(direct.len(), 5, "all 100 gradient LEDs turn blue");
        assert_eq!(head(direct[4], 4), &[CMD_DIRECT, 0x80, 80, 20]);
        aura.save().unwrap();
    }
}
