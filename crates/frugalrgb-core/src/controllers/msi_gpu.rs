//! The RGB chip on MSI graphics cards of the RTX 40 and 50 series: an ITE
//! chip at I2C address 0x68 on port 1 of the card's I2C bus, with 8-bit
//! registers. The protocol and the card table follow OpenRGB's MSI GPU v2
//! controller.
//!
//! The chip lights the card in one colour or runs one of its own effects;
//! it takes no colour per LED, so a gradient shows the zone's colour. A
//! mode change goes through an idle mode: the colours, brightness and
//! speed are written in between, then the mode itself. The chip needs a
//! pause after every write.

use std::sync::MutexGuard;
use std::thread::sleep;
use std::time::Duration;

use super::{hex_rows, Controller};
pub use crate::transport::SharedBus;
use crate::transport::SmBus;
use crate::{Correction, Error, Mode, Result, Rgb, Zone, ZoneWrite};

pub const ADDR: u8 = 0x68;

/// The PCI subsystem vendor of MSI cards.
pub const SUBSYSTEM_VENDOR: u16 = 0x1462;

/// Port of the card's I2C bus the chip sits on.
pub const PORT: u8 = 1;

const REG_MODE: u8 = 0x22;
/// Colour blocks 1 and 2 (blue, green, red), for two-colour effects.
const REG_COLOR_BLOCKS: [u8; 2] = [0x27, 0x28];
/// Unknown; OpenRGB clears it before every mode change.
const REG_UNKNOWN: u8 = 0x2E;
const REG_RED: u8 = 0x30;
const REG_GREEN: u8 = 0x31;
const REG_BLUE: u8 = 0x32;
const REG_BRIGHTNESS: u8 = 0x36;
const REG_SPEED: u8 = 0x38;
const REG_SAVE: u8 = 0x3F;
/// Effect direction, and whether an effect takes the user's colours.
const REG_CONTROL: u8 = 0x46;

const MODE_IDLE: u8 = 0x1C;
const MODE_OFF: u8 = 0x01;
const MODE_STATIC: u8 = 0x13;
const MODE_BREATHING: u8 = 0x04;
const MODE_FLASHING: u8 = 0x02;
const MODE_MAGIC: u8 = 0x07;
const MODE_RAINBOW: u8 = 0x08;

/// Rightward effects, in the chip's own colours.
const CONTROL_RIGHT: u8 = 0x00;
/// Five brightness steps of 20; frugalRGB always uses the top one.
const BRIGHTNESS_MAX: u8 = 100;
const SETTLE: Duration = Duration::from_millis(20);

const MODES: [Mode; 6] = [
    Mode::Off,
    Mode::Static,
    Mode::Breathing,
    Mode::ColorCycle,
    Mode::Rainbow,
    Mode::Strobe,
];

/// Cards with this chip: PCI device id, subsystem device id, name. The
/// same subsystem id can come with different chips.
const CARDS: [(u16, u16, &str); 47] = [
    (0x2882, 0x5160, "RTX 4060 Gaming X"),
    (0x2882, 0x5164, "RTX 4060 Gaming X NV Edition"),
    (0x2803, 0x5152, "RTX 4060 Ti Gaming X"),
    (0x2805, 0x5172, "RTX 4060 Ti 16GB Gaming X"),
    (0x2805, 0x5171, "RTX 4060 Ti 16GB Gaming X Slim White"),
    (0x2786, 0x5136, "RTX 4070 Gaming X Trio"),
    (0x2786, 0x513F, "RTX 4070 Gaming X Slim"),
    (0x2786, 0xE131, "RTX 4070 Gaming X Slim White"),
    (0x2783, 0x513F, "RTX 4070 SUPER Gaming X Slim"),
    (0x2783, 0xE131, "RTX 4070 SUPER Gaming X Slim White"),
    (0x2783, 0xE134, "RTX 4070 SUPER Gaming X Slim MLG"),
    (0x2782, 0x5132, "RTX 4070 Ti Gaming X Trio"),
    (0x2782, 0x5139, "RTX 4070 Ti Gaming X Trio White"),
    (0x2782, 0xE132, "RTX 4070 Ti Gaming X Slim White"),
    (0x2782, 0x5133, "RTX 4070 Ti Suprim X Trio"),
    (0x2705, 0x5139, "RTX 4070 Ti SUPER Gaming X Trio White"),
    (0x2705, 0xE130, "RTX 4070 Ti SUPER Gaming Slim"),
    (0x2705, 0xE13D, "RTX 4070 Ti SUPER Gaming X Slim"),
    (0x2705, 0xE13E, "RTX 4070 Ti SUPER Gaming White X Slim"),
    (0x2705, 0xE132, "RTX 4070 Ti SUPER Gaming White X Slim"),
    (0x2704, 0x511A, "RTX 4080 Gaming X Slim White"),
    (0x2704, 0x5111, "RTX 4080 Gaming X Trio"),
    (0x2704, 0x5115, "RTX 4080 Gaming X Trio White"),
    (0x2704, 0x5110, "RTX 4080 Suprim X"),
    (0x2702, 0x5117, "RTX 4080 SUPER Gaming X Slim"),
    (0x2702, 0x511A, "RTX 4080 SUPER Gaming X Slim White"),
    (0x2702, 0x5110, "RTX 4080 SUPER Suprim X"),
    (0x2702, 0x5111, "RTX 4080 SUPER Gaming X Trio"),
    (0x2684, 0x5103, "RTX 4090 Gaming X Trio"),
    (0x2684, 0x510B, "RTX 4090 Gaming X Slim"),
    (0x2684, 0x5104, "RTX 4090 Suprim Liquid X"),
    (0x2684, 0x5102, "RTX 4090 Suprim X"),
    (0x2684, 0x5105, "RTX 4090 Suprim X Classic"),
    (0x2D04, 0x5354, "RTX 5060 Ti Gaming OC"),
    (0x2D05, 0x5372, "RTX 5060 8G Gaming Trio OC"),
    (0x2D04, 0x5353, "RTX 5060 Ti 16G Gaming Trio OC"),
    (0x2F04, 0x5322, "RTX 5070 Gaming Trio"),
    (0x2C05, 0x5315, "RTX 5070 Ti Gaming Trio OC Plus"),
    (0x2C05, 0x5314, "RTX 5070 Ti VANGUARD SOC"),
    (0x2C02, 0x5315, "RTX 5080 Gaming Trio OC"),
    (0x2C02, 0x5314, "RTX 5080 VANGUARD OC SOC"),
    (0x2C02, 0x5313, "RTX 5080 SUPRIM SOC"),
    (0x2C02, 0x5312, "RTX 5080 SUPRIM LIQUID SOC"),
    (0x2B85, 0x5303, "RTX 5090 Gaming Trio OC"),
    (0x2B85, 0x5302, "RTX 5090 VANGUARD SOC"),
    (0x2B85, 0x5301, "RTX 5090 SUPRIM SOC"),
    (0x2B85, 0x5300, "RTX 5090 SUPRIM LIQUID SOC"),
];

/// The name of the MSI card with these PCI ids, if it has this chip.
pub fn card(device: u16, subsystem_device: u16) -> Option<&'static str> {
    CARDS.iter().find(|(d, s, _)| *d == device && *s == subsystem_device).map(|(_, _, name)| *name)
}

/// Whether something answers at the chip's address on `bus`.
pub fn probe(bus: &mut dyn SmBus) -> bool {
    bus.read_byte_data(ADDR, REG_MODE).is_ok()
}

fn lock(bus: &SharedBus) -> Result<MutexGuard<'_, dyn SmBus + 'static>> {
    bus.lock().map_err(|_| Error::Io("I2C bus is unusable after an earlier failure".into()))
}

/// Speed 0 (fastest) to 5 as the chip's three steps: 0x01 fast to 0x04 slow.
fn speed_value(speed: u8) -> u8 {
    match speed {
        0 | 1 => 0x01,
        2 | 3 => 0x02,
        _ => 0x04,
    }
}

pub struct MsiGpu {
    bus: SharedBus,
    name: String,
    zones: Vec<Zone>,
    mode: Mode,
    speed: u8,
    correction: Correction,
    settle: Duration,
}

impl MsiGpu {
    /// The chip of the card called `card` (from [`card`]) on `bus`.
    pub fn new(bus: SharedBus, card: &str) -> Self {
        MsiGpu {
            bus,
            name: format!("MSI {card}"),
            zones: vec![Zone::new(0, "GPU").blend()],
            mode: Mode::Static,
            speed: 2,
            correction: Correction::default(),
            settle: SETTLE,
        }
    }

    fn write(&self, bus: &mut dyn SmBus, reg: u8, value: u8) -> Result<()> {
        bus.write_byte_data(ADDR, reg, value)?;
        sleep(self.settle);
        Ok(())
    }

    fn write_block(&self, bus: &mut dyn SmBus, reg: u8, [r, g, b]: Rgb) -> Result<()> {
        bus.write_i2c_block(ADDR, reg, &[b, g, r])?;
        sleep(self.settle);
        Ok(())
    }

    /// Show `color` in the current mode; no colour switches the card off.
    fn show(&self, color: Option<Rgb>) -> Result<()> {
        let mode = if color.is_some() { self.mode } else { Mode::Off };
        let color = self.correction.apply(color.unwrap_or([0, 0, 0]));
        let mut guard = lock(&self.bus)?;
        let bus = &mut *guard;

        if mode == Mode::Rainbow {
            self.write(bus, REG_CONTROL, CONTROL_RIGHT)?;
        }
        self.write(bus, REG_UNKNOWN, 0x00)?;
        self.write(bus, REG_MODE, MODE_IDLE)?;
        let value = match mode {
            Mode::Off => MODE_OFF,
            Mode::Static | Mode::Gradient | Mode::Strobe => {
                self.write(bus, REG_RED, color[0])?;
                self.write(bus, REG_GREEN, color[1])?;
                self.write(bus, REG_BLUE, color[2])?;
                if mode == Mode::Strobe { MODE_FLASHING } else { MODE_STATIC }
            }
            Mode::Breathing => {
                // Both colours of the effect, so it breathes in one
                for reg in REG_COLOR_BLOCKS {
                    self.write_block(bus, reg, color)?;
                }
                MODE_BREATHING
            }
            Mode::ColorCycle => {
                self.write(bus, REG_CONTROL, CONTROL_RIGHT)?;
                MODE_MAGIC
            }
            Mode::Rainbow => MODE_RAINBOW,
        };
        if mode != Mode::Off {
            self.write(bus, REG_BRIGHTNESS, BRIGHTNESS_MAX)?;
            if mode.is_animated() {
                self.write(bus, REG_SPEED, speed_value(self.speed))?;
            }
        }
        self.write(bus, REG_MODE, value)
    }
}

impl Controller for MsiGpu {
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

    /// Kept for [`write_zones`](Controller::write_zones): the chip takes
    /// the colour before the mode.
    fn set_mode(&mut self, mode: Mode, speed: u8) -> Result<()> {
        self.mode = mode;
        self.speed = speed;
        Ok(())
    }

    fn write_zones(&mut self, zones: &[ZoneWrite]) -> Result<()> {
        match zones.iter().rev().find(|zw| zw.zone == 0) {
            Some(zw) => self.show(zw.color),
            None => Ok(()),
        }
    }

    fn facts(&self) -> Vec<(&'static str, String)> {
        vec![("Address", format!("0x{ADDR:02X} on port {PORT}"))]
    }

    fn dump(&mut self) -> Option<(String, String)> {
        let title = format!("MSI GPU chip at 0x{ADDR:02X} ({})", self.name);
        let Ok(mut bus) = lock(&self.bus) else {
            return Some((title, "The bus is unusable\n".to_string()));
        };
        // Unreadable registers show as FF
        let start = 0x20u8;
        let registers: Vec<u8> = (start..0x50).map(|reg| bus.read_byte_data(ADDR, reg).unwrap_or(0xFF)).collect();
        Some((title, format!("Registers\n{}", hex_rows(&registers, usize::from(start)))))
    }

    fn supports_save(&self) -> bool {
        true
    }

    fn save(&mut self) -> Result<()> {
        let mut bus = lock(&self.bus)?;
        self.write(&mut *bus, REG_SAVE, 0x00)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug, PartialEq)]
    enum Write {
        Byte(u8, u8),
        Block(u8, Vec<u8>),
    }

    struct FakeChip {
        writes: Arc<Mutex<Vec<Write>>>,
    }

    impl SmBus for FakeChip {
        fn read_byte_data(&mut self, addr: u8, _cmd: u8) -> Result<u8> {
            assert_eq!(addr, ADDR);
            Ok(0)
        }
        fn write_byte_data(&mut self, addr: u8, cmd: u8, value: u8) -> Result<()> {
            assert_eq!(addr, ADDR);
            self.writes.lock().unwrap().push(Write::Byte(cmd, value));
            Ok(())
        }
        fn write_word_data(&mut self, _: u8, _: u8, _: u16) -> Result<()> {
            panic!("the chip takes bytes and blocks")
        }
        fn write_block_data(&mut self, _: u8, _: u8, _: &[u8]) -> Result<()> {
            panic!("the chip takes I2C blocks, without a length byte")
        }
        fn write_i2c_block(&mut self, addr: u8, cmd: u8, data: &[u8]) -> Result<()> {
            assert_eq!(addr, ADDR);
            self.writes.lock().unwrap().push(Write::Block(cmd, data.to_vec()));
            Ok(())
        }
    }

    fn gpu() -> (MsiGpu, Arc<Mutex<Vec<Write>>>) {
        let writes = Arc::new(Mutex::new(Vec::new()));
        let bus: SharedBus = Arc::new(Mutex::new(FakeChip { writes: Arc::clone(&writes) }));
        let mut gpu = MsiGpu::new(bus, card(0x2783, 0x513F).unwrap());
        gpu.settle = Duration::ZERO;
        (gpu, writes)
    }

    fn taken(writes: &Arc<Mutex<Vec<Write>>>) -> Vec<Write> {
        std::mem::take(&mut *writes.lock().unwrap())
    }

    use Write::{Block, Byte};

    #[test]
    fn cards_are_found_by_chip_and_subsystem() {
        assert_eq!(card(0x2783, 0x513F), Some("RTX 4070 SUPER Gaming X Slim"));
        assert_eq!(card(0x2786, 0x513F), Some("RTX 4070 Gaming X Slim"));
        assert_eq!(card(0x2783, 0x0001), None);
        let (gpu, _) = gpu();
        assert_eq!(gpu.name(), "MSI RTX 4070 SUPER Gaming X Slim");
    }

    #[test]
    fn static_goes_through_idle_then_sets_the_colour_and_the_mode() {
        let (mut gpu, writes) = gpu();
        gpu.apply(Mode::Static, 2, &[ZoneWrite::lit(0, [255, 128, 0])]).unwrap();
        assert_eq!(
            taken(&writes),
            [
                Byte(REG_UNKNOWN, 0),
                Byte(REG_MODE, MODE_IDLE),
                Byte(REG_RED, 255),
                Byte(REG_GREEN, 128),
                Byte(REG_BLUE, 0),
                Byte(REG_BRIGHTNESS, 100),
                Byte(REG_MODE, MODE_STATIC),
            ]
        );
    }

    #[test]
    fn a_gradient_shows_the_zone_colour() {
        let (mut gpu, writes) = gpu();
        gpu.apply(Mode::Gradient, 2, &[ZoneWrite::lit(0, [1, 2, 3])]).unwrap();
        assert_eq!(taken(&writes).last(), Some(&Byte(REG_MODE, MODE_STATIC)));
    }

    #[test]
    fn breathing_writes_both_colour_blocks_blue_first() {
        let (mut gpu, writes) = gpu();
        gpu.apply(Mode::Breathing, 0, &[ZoneWrite::lit(0, [10, 20, 30])]).unwrap();
        assert_eq!(
            taken(&writes),
            [
                Byte(REG_UNKNOWN, 0),
                Byte(REG_MODE, MODE_IDLE),
                Block(0x27, vec![30, 20, 10]),
                Block(0x28, vec![30, 20, 10]),
                Byte(REG_BRIGHTNESS, 100),
                Byte(REG_SPEED, 0x01),
                Byte(REG_MODE, MODE_BREATHING),
            ]
        );
    }

    #[test]
    fn rainbow_and_colour_cycle_run_in_the_chip_colours() {
        let (mut gpu, writes) = gpu();
        gpu.apply(Mode::Rainbow, 5, &[ZoneWrite::lit(0, [1, 2, 3])]).unwrap();
        let rainbow = taken(&writes);
        assert_eq!(rainbow[0], Byte(REG_CONTROL, CONTROL_RIGHT));
        assert_eq!(rainbow[rainbow.len() - 2..], [Byte(REG_SPEED, 0x04), Byte(REG_MODE, MODE_RAINBOW)]);

        gpu.apply(Mode::ColorCycle, 2, &[ZoneWrite::lit(0, [1, 2, 3])]).unwrap();
        let cycle = taken(&writes);
        assert!(cycle.contains(&Byte(REG_CONTROL, CONTROL_RIGHT)));
        assert_eq!(cycle[cycle.len() - 2..], [Byte(REG_SPEED, 0x02), Byte(REG_MODE, MODE_MAGIC)]);
    }

    #[test]
    fn a_dark_zone_or_off_switches_the_card_off() {
        let (mut gpu, writes) = gpu();
        let off = [Byte(REG_UNKNOWN, 0), Byte(REG_MODE, MODE_IDLE), Byte(REG_MODE, MODE_OFF)];
        gpu.apply(Mode::Static, 2, &[ZoneWrite::off(0)]).unwrap();
        assert_eq!(taken(&writes), off);
        gpu.apply(Mode::Off, 2, &[ZoneWrite::lit(0, [1, 2, 3])]).unwrap();
        assert_eq!(taken(&writes), off);
    }

    #[test]
    fn colours_are_calibrated_and_saved_through_the_save_register() {
        let (mut gpu, writes) = gpu();
        gpu.set_correction(Correction([1.0, 0.5, 1.0]));
        gpu.apply(Mode::Static, 2, &[ZoneWrite::lit(0, [200, 200, 200])]).unwrap();
        assert!(taken(&writes).contains(&Byte(REG_GREEN, 100)));
        assert!(gpu.saves(Mode::Static) && gpu.saves(Mode::Gradient) && gpu.saves(Mode::Rainbow));
        gpu.save().unwrap();
        assert_eq!(taken(&writes), [Byte(REG_SAVE, 0)]);
    }
}
