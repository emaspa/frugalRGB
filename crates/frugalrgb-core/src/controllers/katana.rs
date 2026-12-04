//! Creative Sound BlasterX Katana soundbar over USB HID (VID 0x041E).
//!
//! 64-byte frames `[0x5A magic, command, data length, data...]` on the
//! 64-byte HID interface (interface 4). Lighting is command 0x3A with
//! subcommands; state is stored per pattern *type* inside the currently
//! active device profile, so all writes edit (and persist to) that profile:
//!
//! ```text
//! 0x3A 0x10                                  get active profile number
//! 0x3A 0x08 <prof> <type>                    set active pattern type
//! 0x3A 0x04 0x00 <type> <ngroups> 0x00 <49 x slot>   LED -> palette-slot map
//! 0x3A 0x0A 0x00 <type> 0x01 <slot> <entries>        set palette entries
//! 0x3A 0x0A 0x00 <type> 0x03 <period LE16>           set speed (60000/BPM)
//! 0x3A 0x06 <0|1>                            lights off/on
//! ```
//!
//! Palette entries are 4 bytes: `[alpha, blue, green, red]`. The bar has 49
//! LEDs addressed through 7 groups of 7. Sets are acknowledged with an 0x02
//! frame carrying result code 0x00; gets are answered with an echo frame.
//!
//! The pattern names a palette slot for each LED, so the static type can
//! show a gradient: its colours are folded into the seven slots mood mode
//! uses (2-8), as no more slots are known to exist. Like every write here,
//! a gradient is stored in the active profile.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::Controller;
use crate::transport::HidTransport;
use crate::{Correction, Error, LedWrite, Mode, Result, Rgb, Zone, ZoneWrite};

pub const VID: u16 = 0x041E;
pub const PID: u16 = 0x3247;
pub const COMMAND_INTERFACE: i32 = 4;

const PACKET_SIZE: usize = 64;
const MAGIC: u8 = 0x5A;
const CMD_ERROR: u8 = 0x02;
const CMD_SYSINFO: u8 = 0x07;
const CMD_LIGHTING: u8 = 0x3A;

const SUB_SET_PATTERN: u8 = 0x04;
const SUB_ONOFF: u8 = 0x06;
const SUB_SET_TYPE: u8 = 0x08;
const SUB_SET_PARAM: u8 = 0x0A;
const SUB_CUR_PROFILE: u8 = 0x10;

const PARAM_PALETTE: u8 = 0x01;
const PARAM_SPEED: u8 = 0x03;

const TYPE_PULSATE: u8 = 0x01; // breathing
const TYPE_STATIC: u8 = 0x03; // solo (1 colour) / mood (7 zone colours)
const TYPE_WAVE: u8 = 0x04;
const TYPE_CYCLE: u8 = 0x05; // moving rainbow

const NUM_LEDS: usize = 49;
const NUM_GROUPS: usize = 7;

/// Speed 0 (fastest) to 5 (slowest) as effect period in ms.
const SPEED_PERIODS: [u16; 6] = [250, 500, 1000, 2500, 4000, 6000];

/// ROYGBIV in device `[alpha, blue, green, red]` order (factory rainbow).
const RAINBOW_PALETTE: [u8; 28] = [
    0xFF, 0x00, 0x00, 0xFF, // red
    0xFF, 0x00, 0x7F, 0xFF, // orange
    0xFF, 0x00, 0xFF, 0xFF, // yellow
    0xFF, 0x00, 0xFF, 0x00, // green
    0xFF, 0xFF, 0x00, 0x00, // blue
    0xFF, 0x82, 0x00, 0x4B, // indigo
    0xFF, 0xFF, 0x00, 0x8B, // violet
];

const MODES: [Mode; 6] = [
    Mode::Off,
    Mode::Static,
    Mode::Breathing,
    Mode::ColorCycle,
    Mode::Rainbow,
    Mode::Gradient,
];

/// LEDs per group zone.
const GROUP_LEDS: usize = NUM_LEDS / NUM_GROUPS;
/// The palette slots a gradient is folded into: mood mode's.
const GRADIENT_SLOTS: [u8; 7] = [2, 3, 4, 5, 6, 7, 8];

const REPLY_WINDOW: Duration = Duration::from_secs(1);
const READ_TIMEOUT_MS: i32 = 500;

/// Device state already written, so unchanged values are not sent again.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Written {
    Type,
    Pattern(u8),
    Palette(u8, u8),
    Speed(u8),
    Lights,
}

pub struct Katana {
    dev: Box<dyn HidTransport>,
    firmware: String,
    profile: u8,
    mode: Mode,
    speed: u8,
    correction: Correction,
    /// Colour per LED group; index 0 is zone 1.
    zone_colors: [Rgb; NUM_GROUPS],
    written: HashMap<Written, Vec<u8>>,
    zones: Vec<Zone>,
}

impl Katana {
    /// Query firmware and active profile. Returns `None` when `dev` is not
    /// the soundbar's command interface.
    pub fn probe(dev: Box<dyn HidTransport>) -> Result<Option<Self>> {
        let mut zones = vec![Zone::all(0, "All Zones")];
        // Every LED has a group card on top of "All Zones", so the groups
        // are where a gradient shows
        zones.extend((1..=NUM_GROUPS as u8).map(|z| Zone::new(z, format!("Zone {z}")).addressable(GROUP_LEDS as u16)));

        let mut katana = Katana {
            dev,
            firmware: String::new(),
            profile: 0,
            mode: Mode::Static,
            speed: 3,
            correction: Correction::default(),
            zone_colors: [[255, 255, 255]; NUM_GROUPS],
            written: HashMap::new(),
            zones,
        };

        // Firmware version: command 0x07, data 0x02, answered in ASCII
        katana.write_frame(CMD_SYSINFO, &[0x02])?;
        let deadline = Instant::now() + REPLY_WINDOW;
        while Instant::now() < deadline {
            let resp = katana.read_frame()?;
            if resp.len() > 3 && resp[1] == CMD_SYSINFO {
                let end = (3 + usize::from(resp[2])).min(resp.len());
                katana.firmware = resp[3..end]
                    .iter()
                    .take_while(|&&b| b != 0)
                    .map(|&b| if b.is_ascii() { b as char } else { char::REPLACEMENT_CHARACTER })
                    .collect();
                break;
            }
        }
        if katana.firmware.is_empty() {
            return Ok(None);
        }

        katana.profile = match katana.lighting_get(&[SUB_CUR_PROFILE])? {
            Some(reply) if reply.len() > 1 => reply[1],
            _ => 0,
        };
        log::info!(
            "Found Sound BlasterX Katana (fw {}, profile {})",
            katana.firmware,
            katana.profile
        );
        Ok(Some(katana))
    }

    pub fn firmware(&self) -> &str {
        &self.firmware
    }

    // -- Low-level protocol --

    fn write_frame(&mut self, cmd: u8, data: &[u8]) -> Result<()> {
        // Leading 0x00 is the (unnumbered) report ID; the frame is padded
        let mut buf = [0u8; PACKET_SIZE + 1];
        buf[1] = MAGIC;
        buf[2] = cmd;
        buf[3] = data.len() as u8;
        buf[4..4 + data.len()].copy_from_slice(data);
        self.dev
            .write(&buf)
            .map_err(|e| Error::Io(format!("Katana HID write failed: {e}")))
    }

    fn read_frame(&mut self) -> Result<Vec<u8>> {
        self.dev.read(PACKET_SIZE, READ_TIMEOUT_MS)
    }

    /// Send a lighting set command and wait for its 0x02 ack.
    fn lighting_set(&mut self, data: &[u8]) -> Result<()> {
        self.write_frame(CMD_LIGHTING, data)?;
        let sub = data[0];
        let deadline = Instant::now() + REPLY_WINDOW;
        while Instant::now() < deadline {
            let resp = self.read_frame()?;
            // Ack frame: 5a 02 <len> 3a <code> <sub> <echo...>
            if resp.len() > 5 && resp[1] == CMD_ERROR && resp[3] == CMD_LIGHTING && resp[5] == sub {
                if resp[4] != 0x00 {
                    return Err(Error::Protocol(format!(
                        "Katana rejected lighting sub 0x{sub:02X} (code 0x{:02X})",
                        resp[4]
                    )));
                }
                return Ok(());
            }
            // Anything else is an async event (volume, input, ...)
        }
        log::debug!("Katana: no ack for lighting sub 0x{sub:02X}");
        Ok(())
    }

    /// Send a lighting query and return the reply's data bytes, echo first.
    fn lighting_get(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>> {
        self.write_frame(CMD_LIGHTING, data)?;
        let sub = data[0];
        let deadline = Instant::now() + REPLY_WINDOW;
        while Instant::now() < deadline {
            let resp = self.read_frame()?;
            if resp.len() > 3 && resp[1] == CMD_LIGHTING && resp[3] == sub {
                let end = (3 + usize::from(resp[2])).min(resp.len());
                return Ok(Some(resp[3..end].to_vec()));
            }
            if resp.len() > 5 && resp[1] == CMD_ERROR && resp[3] == CMD_LIGHTING && resp[5] == sub {
                return Ok(None);
            }
        }
        Ok(None)
    }

    // -- Cached device writes --

    fn set_if_changed(&mut self, key: Written, value: &[u8], command: &[u8]) -> Result<()> {
        if self.written.get(&key).map(Vec::as_slice) != Some(value) {
            self.lighting_set(command)?;
            self.written.insert(key, value.to_vec());
        }
        Ok(())
    }

    fn write_type(&mut self, ptype: u8) -> Result<()> {
        let command = [SUB_SET_TYPE, self.profile, ptype];
        self.set_if_changed(Written::Type, &[ptype], &command)
    }

    /// `groups`: palette slot per LED group, expanded to all 49 LEDs.
    fn write_pattern(&mut self, ptype: u8, groups: [u8; NUM_GROUPS]) -> Result<()> {
        let mut slots = [0u8; NUM_LEDS];
        for (led, slot) in slots.iter_mut().enumerate() {
            *slot = groups[led / GROUP_LEDS];
        }
        self.write_led_pattern(ptype, &slots)
    }

    /// `slots`: palette slot per LED.
    fn write_led_pattern(&mut self, ptype: u8, slots: &[u8; NUM_LEDS]) -> Result<()> {
        let mut distinct = slots.to_vec();
        distinct.sort_unstable();
        distinct.dedup();

        let mut command = vec![SUB_SET_PATTERN, 0x00, ptype, distinct.len() as u8, 0x00];
        command.extend_from_slice(slots);
        self.set_if_changed(Written::Pattern(ptype), slots, &command)
    }

    fn write_palette(&mut self, ptype: u8, start_slot: u8, entries: &[u8], prefix: u8) -> Result<()> {
        let mut command = vec![SUB_SET_PARAM, prefix, ptype, PARAM_PALETTE, start_slot];
        command.extend_from_slice(entries);
        self.set_if_changed(Written::Palette(ptype, start_slot), entries, &command)
    }

    fn write_speed(&mut self, ptype: u8) -> Result<()> {
        let period = SPEED_PERIODS[usize::from(self.speed.min(5))].to_le_bytes();
        let command = [SUB_SET_PARAM, 0x00, ptype, PARAM_SPEED, period[0], period[1]];
        self.set_if_changed(Written::Speed(ptype), &period, &command)
    }

    fn write_lights(&mut self, on: bool) -> Result<()> {
        let on = u8::from(on);
        self.set_if_changed(Written::Lights, &[on], &[SUB_ONOFF, on])
    }

    fn commit(&mut self) -> Result<()> {
        let rainbow_groups = [1, 2, 3, 4, 5, 6, 7];
        match self.mode {
            Mode::Off => return self.write_lights(false),

            Mode::Static | Mode::Gradient => {
                self.write_type(TYPE_STATIC)?;
                let colors = self.zone_colors;
                if colors.iter().all(|c| *c == colors[0]) {
                    // Solo: every LED on palette slot 1
                    self.write_pattern(TYPE_STATIC, [1; NUM_GROUPS])?;
                    self.write_palette(TYPE_STATIC, 1, &palette_entry(colors[0]), 0x00)?;
                } else {
                    // Mood: LED groups on slots 2-8, one colour each
                    self.write_pattern(TYPE_STATIC, [2, 3, 4, 5, 6, 7, 8])?;
                    let entries: Vec<u8> = colors.iter().flat_map(|c| palette_entry(*c)).collect();
                    self.write_palette(TYPE_STATIC, 2, &entries, 0x00)?;
                }
            }

            Mode::Breathing => {
                self.write_type(TYPE_PULSATE)?;
                self.write_speed(TYPE_PULSATE)?;
                // Pulsate only accepts palette writes with the 0x01 prefix.
                // If it refuses, the device keeps its stored pulsate colour.
                let entry = palette_entry(self.zone_colors[0]);
                match self.write_palette(TYPE_PULSATE, 1, &entry, 0x01) {
                    Err(e @ (Error::Io(_) | Error::Protocol(_))) => {
                        log::debug!("Katana: pulsate colour not accepted: {e}");
                    }
                    other => other?,
                }
            }

            Mode::ColorCycle => {
                self.write_type(TYPE_CYCLE)?;
                self.write_pattern(TYPE_CYCLE, rainbow_groups)?;
                self.write_palette(TYPE_CYCLE, 1, &RAINBOW_PALETTE, 0x00)?;
                self.write_speed(TYPE_CYCLE)?;
            }

            Mode::Rainbow => {
                self.write_type(TYPE_WAVE)?;
                self.write_pattern(TYPE_WAVE, rainbow_groups)?;
                self.write_palette(TYPE_WAVE, 1, &RAINBOW_PALETTE, 0x00)?;
                self.write_speed(TYPE_WAVE)?;
            }

            // No hardware strobe; the lights are simply kept on
            Mode::Strobe => {}
        }
        self.write_lights(true)
    }
}

fn palette_entry([r, g, b]: Rgb) -> [u8; 4] {
    [0xFF, b, g, r]
}

fn distance(a: Rgb, b: Rgb) -> u32 {
    (0..3).map(|i| (i32::from(a[i]) - i32::from(b[i])).pow(2) as u32).sum()
}

/// At most `size` colours standing in for `leds`, and the index of each
/// LED's colour among them. Exact when `leds` has few enough distinct
/// colours; otherwise the two closest colours are merged (weighted by how
/// many LEDs show them) until few enough remain.
fn fold_palette(leds: &[Rgb], size: usize) -> (Vec<Rgb>, Vec<usize>) {
    let mut colors: Vec<(Rgb, u32)> = Vec::new();
    for &led in leds {
        match colors.iter_mut().find(|(c, _)| *c == led) {
            Some((_, n)) => *n += 1,
            None => colors.push((led, 1)),
        }
    }
    while colors.len() > size {
        let mut closest = (0, 1, u32::MAX);
        for i in 0..colors.len() {
            for j in i + 1..colors.len() {
                let d = distance(colors[i].0, colors[j].0);
                if d < closest.2 {
                    closest = (i, j, d);
                }
            }
        }
        let (i, j, _) = closest;
        let ((a, na), (b, nb)) = (colors[i], colors[j]);
        let n = na + nb;
        let mix = |k: usize| ((u32::from(a[k]) * na + u32::from(b[k]) * nb + n / 2) / n) as u8;
        colors[i] = ([mix(0), mix(1), mix(2)], n);
        colors.remove(j);
    }
    let palette: Vec<Rgb> = colors.into_iter().map(|(c, _)| c).collect();
    let index = leds
        .iter()
        .map(|&led| (0..palette.len()).min_by_key(|&i| distance(palette[i], led)).unwrap_or(0))
        .collect();
    (palette, index)
}

impl Controller for Katana {
    fn facts(&self) -> Vec<(&'static str, String)> {
        vec![("Firmware", self.firmware.clone()), ("Lighting profile", self.profile.to_string())]
    }

    fn name(&self) -> &str {
        "Sound BlasterX Katana"
    }

    fn zones(&self) -> &[Zone] {
        &self.zones
    }

    fn supported_modes(&self) -> &'static [Mode] {
        &MODES
    }

    fn hardware_animates(&self, mode: Mode) -> bool {
        MODES.contains(&mode)
    }

    fn set_correction(&mut self, correction: Correction) {
        self.correction = correction;
    }

    fn set_mode(&mut self, mode: Mode, speed: u8) -> Result<()> {
        self.mode = mode;
        self.speed = speed;
        Ok(())
    }

    fn write_leds(&mut self, zones: &[ZoneWrite], leds: &[LedWrite]) -> Result<()> {
        // "All Zones" first, then the groups on top, as for a static write
        let mut frame = [[0u8; 3]; NUM_LEDS];
        let mut ordered: Vec<&ZoneWrite> = zones.iter().filter(|zw| zw.zone == 0).collect();
        ordered.extend(zones.iter().filter(|zw| zw.zone != 0));
        for zw in ordered {
            let color = self.correction.apply(zw.color.unwrap_or([0, 0, 0]));
            match usize::from(zw.zone) {
                0 => frame = [color; NUM_LEDS],
                z if z <= NUM_GROUPS => frame[(z - 1) * GROUP_LEDS..z * GROUP_LEDS].fill(color),
                _ => {}
            }
        }
        for lw in leds {
            let z = usize::from(lw.zone);
            if (1..=NUM_GROUPS).contains(&z) {
                let group = &mut frame[(z - 1) * GROUP_LEDS..z * GROUP_LEDS];
                for (led, &color) in group.iter_mut().zip(&lw.leds) {
                    *led = self.correction.apply(color);
                }
            }
        }
        for (group, color) in self.zone_colors.iter_mut().enumerate() {
            *color = frame[group * GROUP_LEDS];
        }

        let (palette, index) = fold_palette(&frame, GRADIENT_SLOTS.len());
        let mut slots = [0u8; NUM_LEDS];
        for (slot, &i) in slots.iter_mut().zip(&index) {
            *slot = GRADIENT_SLOTS[i];
        }
        let mut entries: Vec<u8> = palette.iter().flat_map(|&c| palette_entry(c)).collect();
        entries.resize(4 * GRADIENT_SLOTS.len(), 0);

        self.write_type(TYPE_STATIC)?;
        self.write_led_pattern(TYPE_STATIC, &slots)?;
        self.write_palette(TYPE_STATIC, GRADIENT_SLOTS[0], &entries, 0x00)?;
        self.write_lights(true)
    }

    fn write_zones(&mut self, zones: &[ZoneWrite]) -> Result<()> {
        for zw in zones {
            // The effect is global here, so a dark zone is a black one
            let color = self.correction.apply(zw.color.unwrap_or([0, 0, 0]));
            match usize::from(zw.zone) {
                0 => self.zone_colors = [color; NUM_GROUPS],
                z if z <= NUM_GROUPS => self.zone_colors[z - 1] = color,
                _ => {}
            }
        }
        self.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Answers the probe, acks every lighting set and records the frames.
    struct FakeBar {
        last: Vec<u8>,
        sent: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl HidTransport for FakeBar {
        fn write(&mut self, data: &[u8]) -> Result<()> {
            self.last = data.to_vec();
            self.sent.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        fn read(&mut self, _: usize, _: i32) -> Result<Vec<u8>> {
            let (cmd, sub) = (self.last[2], self.last[4]);
            Ok(if cmd == CMD_SYSINFO {
                vec![MAGIC, CMD_SYSINFO, 4, b'1', b'.', b'0', 0]
            } else if sub == SUB_CUR_PROFILE {
                vec![MAGIC, CMD_LIGHTING, 2, SUB_CUR_PROFILE, 0x02]
            } else {
                vec![MAGIC, CMD_ERROR, 3, CMD_LIGHTING, 0x00, sub]
            })
        }
        fn send_feature_report(&mut self, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn get_feature_report(&mut self, _: u8, _: usize) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    fn open() -> (Katana, Arc<Mutex<Vec<Vec<u8>>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let bar = FakeBar { last: Vec::new(), sent: Arc::clone(&sent) };
        let katana = Katana::probe(Box::new(bar)).unwrap().unwrap();
        sent.lock().unwrap().clear();
        (katana, sent)
    }

    /// The data bytes of each lighting frame sent.
    fn lighting(sent: &Arc<Mutex<Vec<Vec<u8>>>>) -> Vec<Vec<u8>> {
        std::mem::take(&mut *sent.lock().unwrap())
            .into_iter()
            .map(|f| f[4..4 + usize::from(f[3])].to_vec())
            .collect()
    }

    const BLACK: Rgb = [0, 0, 0];
    const WHITE: Rgb = [255, 255, 255];

    /// Black to white and back over a group's seven LEDs.
    fn ramp() -> Vec<Rgb> {
        crate::engine::gradient(BLACK, WHITE, &[], GROUP_LEDS)
    }

    #[test]
    fn the_groups_take_one_colour_per_led() {
        let (katana, _) = open();
        let leds: Vec<u16> = katana.zones().iter().map(|z| z.leds).collect();
        assert_eq!(leds, [0, 7, 7, 7, 7, 7, 7, 7]);
        assert!(katana.supported_modes().contains(&Mode::Gradient));
    }

    #[test]
    fn a_gradient_maps_each_led_to_a_mood_slot() {
        let (mut katana, sent) = open();
        let leds: Vec<LedWrite> = (1..=7).map(|zone| LedWrite { zone, leds: ramp() }).collect();
        katana.write_leds(&[], &leds).unwrap();
        let frames = lighting(&sent);

        // Four distinct shades per ramp, the same in every group
        let shades = [BLACK, [73; 3], [146; 3], [219; 3]];
        assert_eq!(ramp(), [shades[0], shades[1], shades[2], shades[3], shades[3], shades[2], shades[1]]);
        let group = [2, 3, 4, 5, 5, 4, 3];
        let mut pattern = vec![SUB_SET_PATTERN, 0x00, TYPE_STATIC, 4, 0x00];
        pattern.extend(group.iter().cycle().take(NUM_LEDS));
        let mut palette = vec![SUB_SET_PARAM, 0x00, TYPE_STATIC, PARAM_PALETTE, 2];
        palette.extend(shades.iter().flat_map(|&c| palette_entry(c)));
        palette.extend([0u8; 12]);

        assert_eq!(frames, [vec![SUB_SET_TYPE, 0x02, TYPE_STATIC], pattern, palette, vec![SUB_ONOFF, 0x01]]);
    }

    #[test]
    fn many_colours_are_folded_into_seven_slots() {
        let (mut katana, sent) = open();
        let leds: Vec<LedWrite> = (1..=7u8)
            .map(|zone| LedWrite { zone, leds: (0..7u8).map(|i| [zone * 30, i * 36, 0]).collect() })
            .collect();
        katana.write_leds(&[], &leds).unwrap();
        let pattern = lighting(&sent).into_iter().find(|f| f[0] == SUB_SET_PATTERN).unwrap();
        assert_eq!(pattern[3], 7, "seven distinct slots");
        assert!(pattern[5..].iter().all(|s| (2..=8).contains(s)));
        assert_eq!(pattern.len(), 5 + NUM_LEDS);
    }

    #[test]
    fn a_uniform_zone_sits_beside_gradient_groups() {
        let (mut katana, sent) = open();
        let orange = [255, 128, 0];
        katana.write_leds(&[ZoneWrite::lit(1, orange)], &[LedWrite { zone: 2, leds: ramp() }]).unwrap();
        let frames = lighting(&sent);
        let pattern = frames.iter().find(|f| f[0] == SUB_SET_PATTERN).unwrap();
        // Group 1 orange, group 2 the ramp, groups 3-7 dark like the ramp's ends
        assert_eq!(&pattern[5..12], &[2; 7]);
        assert_eq!(&pattern[12..19], &[3, 4, 5, 6, 6, 5, 4]);
        assert!(pattern[19..].iter().all(|&s| s == 3));
    }

    #[test]
    fn a_static_write_after_a_gradient_restores_solo() {
        let (mut katana, sent) = open();
        let leds: Vec<LedWrite> = (1..=7).map(|zone| LedWrite { zone, leds: ramp() }).collect();
        katana.write_leds(&[], &leds).unwrap();
        lighting(&sent);

        katana.set_mode(Mode::Static, 3).unwrap();
        katana.write_zones(&[ZoneWrite::lit(0, WHITE)]).unwrap();
        let frames = lighting(&sent);
        let pattern = frames.iter().find(|f| f[0] == SUB_SET_PATTERN).expect("pattern is sent again");
        assert_eq!(pattern[3], 1);
        assert!(pattern[5..].iter().all(|&s| s == 1));
    }
}
