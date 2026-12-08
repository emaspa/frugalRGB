//! One module per device family. Each controller owns its transport and
//! turns [`ZoneWrite`]s into that device's packets.

use crate::{Correction, Error, LedWrite, Mode, Result, Zone, ZoneWrite};

pub mod asrock;
pub mod aura;
pub mod ene;
pub mod gigabyte;
pub mod katana;
pub mod msi;
pub mod msi_gpu;

/// Bytes as rows of sixteen hex values, each row prefixed with its offset.
pub(crate) fn hex_rows(bytes: &[u8], base: usize) -> String {
    let mut text = String::new();
    for (row, chunk) in bytes.chunks(16).enumerate() {
        let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02X}")).collect();
        text.push_str(&format!("  0x{:04X}: {}\n", base + row * 16, hex.join(" ")));
    }
    text
}

/// What a front end needs to know about a device, detached from the
/// hardware handle so it can be used while a worker thread owns the device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub zones: Vec<Zone>,
    pub supports_save: bool,
    /// The effects [`Controller::save`] can store as they are shown.
    pub saves: Vec<Mode>,
}

impl DeviceInfo {
    pub fn of(ctrl: &dyn Controller) -> Self {
        DeviceInfo {
            name: ctrl.name().to_string(),
            zones: ctrl.zones().to_vec(),
            supports_save: ctrl.supports_save(),
            saves: Mode::ALL.into_iter().filter(|&mode| ctrl.saves(mode)).collect(),
        }
    }

    pub fn all(controllers: &[Box<dyn Controller>]) -> Vec<Self> {
        controllers.iter().map(|c| Self::of(c.as_ref())).collect()
    }
}

pub trait Controller: Send {
    /// Human-readable device name. Preset files key on it, so it is stable.
    fn name(&self) -> &str;

    fn zones(&self) -> &[Zone];

    fn supported_modes(&self) -> &'static [Mode];

    /// True when the device animates `mode` on its own. Otherwise the
    /// software loop streams frames to it.
    fn hardware_animates(&self, mode: Mode) -> bool;

    fn set_correction(&mut self, correction: Correction);

    /// Select the mode the following [`write_zones`](Self::write_zones)
    /// calls are rendered in. Speed runs from 0 (fastest) to 5 (slowest).
    fn set_mode(&mut self, mode: Mode, speed: u8) -> Result<()>;

    /// Write zone states in order and commit them. A zone with no colour is
    /// driven dark even when the active mode ignores colours.
    fn write_zones(&mut self, zones: &[ZoneWrite]) -> Result<()>;

    /// Light zones LED by LED and commit them. Each zone in `leds` takes
    /// its own colours; the zones in `zones` are lit steadily in one colour
    /// (or dark), as [`write_zones`](Self::write_zones) in static mode would.
    /// Only devices with addressable zones ([`Zone::leds`]) can do this.
    fn write_leds(&mut self, zones: &[ZoneWrite], leds: &[LedWrite]) -> Result<()> {
        let _ = (zones, leds);
        Err(Error::Unsupported("per-LED colours"))
    }

    /// Set the mode, then write and commit the zones.
    fn apply(&mut self, mode: Mode, speed: u8, zones: &[ZoneWrite]) -> Result<()> {
        self.set_mode(mode, speed)?;
        self.write_zones(zones)
    }

    /// Short facts about the device for display: firmware, chip, address.
    fn facts(&self) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    /// The device's tables and registers for a diagnostics report, as a
    /// section title and its text. Reads from the device; changes nothing.
    fn dump(&mut self) -> Option<(String, String)> {
        None
    }

    /// Whether [`save`](Self::save) can store the current state in the
    /// device's flash so it survives a power cycle.
    fn supports_save(&self) -> bool {
        false
    }

    fn save(&mut self) -> Result<()> {
        Err(Error::Unsupported("saving to hardware"))
    }

    /// Whether [`save`](Self::save) stores `mode` as it is shown. An effect
    /// frugalRGB animates lives only on the PC, and so does a per-LED
    /// gradient unless the device keeps per-LED colours in flash (then it
    /// says so by overriding this). A device without per-LED zones shows a
    /// gradient as static colours, which it can store.
    fn saves(&self, mode: Mode) -> bool {
        if !self.supports_save() {
            return false;
        }
        match mode {
            Mode::Gradient => self.zones().iter().all(|z| z.leds == 0),
            mode if mode.is_animated() => self.hardware_animates(mode),
            _ => true,
        }
    }
}
