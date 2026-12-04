//! MSI Mystic Light over USB HID, 185-byte protocol.
//!
//! The whole lighting state is one 185-byte feature report (ID 0x52). It is
//! read once, edited in place per zone, and written back as a whole.
//!
//! Boards with per-LED support also take a direct mode: a 0x52 report that
//! hands the headers to the host, then 0x53 reports with one colour per
//! LED. Only the 0x52 state can be stored in flash, so direct mode lasts
//! until the next 0x52 write or power cycle. Both, and the board table,
//! follow OpenRGB's MSIMotherboard185Controller (itself based on the
//! mystic-why project).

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
/// The last effect after which the onboard block stops syncing JRGB and
/// the pipes (OpenRGB's MSI_MODE_LIGHTNING).
const MODE_LIGHTNING: u8 = 0x05;
const MODE_COLOR_SHIFT: u8 = 0x15;
const MODE_RAINBOW: u8 = 0x19;

/// Brightness 0-10; 10 is 100%.
const BRIGHTNESS: u8 = 10;
/// Byte that asks the board to store the state in flash.
const SAVE_FLAG: usize = 184;

/// Onboard-block flag bits: speed-and-brightness bit 7 syncs JRGB; colour
/// flags bit 0 syncs the onboard LEDs, bits 4-5 the pipes.
const SYNC_JRGB: u8 = 0x80;
const SYNC_ONBOARD: u8 = 0x01;
const SYNC_PIPES: u8 = 0x30;

/// From this PID on, JRGB2 lives in the sixth onboard LED's block and that
/// LED in the JCORSAIR outer block (OpenRGB's "mixed mode").
const MIXED_MODE_PID: u16 = 0x7D03;

/// The per-LED report: ID, four header bytes, then 240 RGB triples.
const LED_REPORT_ID: u8 = 0x53;
const LED_SLOTS: usize = 240;
const LED_PACKET_SIZE: usize = 5 + 3 * LED_SLOTS;
/// Effect value that hands a block to the per-LED reports.
const MODE_DIRECT: u8 = 0x25;
/// The addressable chains: JRAINBOW1, JRAINBOW2, then JRAINBOW3 or
/// JCORSAIR (one block serves both). While no chain is longer than its
/// window here, one 0x53 report holds every LED of the board ("sync" mode
/// in OpenRGB).
const SHARED_WINDOWS: [usize; 3] = [40, 40, 120];
/// Past that, each chain gets a 0x53 report of its own, this long at most.
const CHAIN_MAX_LEDS: [u16; 3] = [200, 240, 240];
/// Header bytes of those reports, chain by chain.
const CHAIN_REPORT_HEADERS: [[u8; 4]; 3] = [[MODE_DIRECT, 0x04, 0x00, 0x00], [MODE_DIRECT, 0x04, 0x01, 0x00], [MODE_DIRECT, 0x05, 0x00, 0x00]];
/// Pause after each chain's report, as OpenRGB does.
const HEADER_REPORT_GAP: Duration = Duration::from_millis(13);
/// The JCORSAIR block, which also serves JRAINBOW3.
const CORSAIR_BLOCK: usize = 53;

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
    JRainbow3,
    JCorsair,
    Onboard,
    /// One of the nine individual onboard LEDs, 1-based.
    OnboardLed(u8),
}

impl Slot {
    /// Where the block starts. `mixed` is the layout of PIDs from
    /// [`MIXED_MODE_PID`] on.
    fn offset(self, mixed: bool) -> usize {
        match self {
            Slot::JRgb1 => 1,
            Slot::JPipe1 => 11,
            Slot::JPipe2 => 21,
            Slot::JRainbow1 => 31,
            Slot::JRainbow2 => 42,
            Slot::JRainbow3 | Slot::JCorsair => CORSAIR_BLOCK,
            Slot::Onboard => 74,
            Slot::OnboardLed(6) if mixed => 64,
            Slot::OnboardLed(n) => 74 + 10 * usize::from(n),
            Slot::JRgb2 if mixed => 134,
            Slot::JRgb2 => 174,
        }
    }

    /// Rainbow headers have an eleventh byte: the LED count.
    fn is_rainbow_header(self) -> bool {
        matches!(self, Slot::JRainbow1 | Slot::JRainbow2 | Slot::JRainbow3)
    }

    /// On a board without an onboard zone, writing one of these also sets
    /// the onboard block, as OpenRGB does.
    fn drives_onboard(self) -> bool {
        matches!(self, Slot::JRgb1 | Slot::JRgb2 | Slot::JPipe1 | Slot::JPipe2)
    }

    /// The addressable chain the block feeds in direct mode.
    fn chain(self) -> Option<usize> {
        match self {
            Slot::JRainbow1 => Some(0),
            Slot::JRainbow2 => Some(1),
            Slot::JRainbow3 | Slot::JCorsair => Some(2),
            _ => None,
        }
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
    JRainbow3,
    JCorsair,
    JPipe1,
    JPipe2,
}

impl Header {
    /// Zone ids stay fixed per header so saved presets keep matching.
    fn zone_id(self) -> u8 {
        match self {
            Header::JRainbow1 => 2,
            Header::JRainbow2 => 3,
            Header::JRgb1 => 4,
            Header::JRgb2 => 5,
            Header::JRainbow3 => 6,
            Header::JCorsair => 7,
            Header::JPipe1 => 8,
            Header::JPipe2 => 9,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Header::JRgb1 => "JRGB1",
            Header::JRgb2 => "JRGB2",
            Header::JRainbow1 => "JRAINBOW1",
            Header::JRainbow2 => "JRAINBOW2",
            Header::JRainbow3 => "JRAINBOW3",
            Header::JCorsair => "JCORSAIR",
            Header::JPipe1 => "JPIPE1",
            Header::JPipe2 => "JPIPE2",
        }
    }

    fn slot(self) -> Slot {
        match self {
            Header::JRgb1 => Slot::JRgb1,
            Header::JRgb2 => Slot::JRgb2,
            Header::JRainbow1 => Slot::JRainbow1,
            Header::JRainbow2 => Slot::JRainbow2,
            Header::JRainbow3 => Slot::JRainbow3,
            Header::JCorsair => Slot::JCorsair,
            Header::JPipe1 => Slot::JPipe1,
            Header::JPipe2 => Slot::JPipe2,
        }
    }
}

/// How a board takes per-LED colours, per OpenRGB.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direct {
    /// One colour per LED: the gradient effect.
    PerLed,
    /// Only one colour per zone; frugalRGB has no use for that mode.
    ZoneBased,
    Disabled,
}

/// A board's header cards, and whether it has an onboard zone card.
type Headers = (&'static [Header], bool);

/// A board this implementation knows the layout of.
pub struct Board {
    pub pid: u16,
    pub name: &'static str,
    /// Onboard LEDs, each with a block of its own (up to nine).
    pub onboard_leds: u8,
    /// LEDs on JPIPE1 and JPIPE2, which take one colour each.
    pub pipe_leds: [u8; 2],
    /// JRGB slots in the per-LED report.
    pub jrgb_slots: u8,
    pub headers: &'static [Header],
    pub onboard_zone: bool,
    pub direct: Direct,
    /// Oldest firmware (APROM version) the layout holds for; 0 for any.
    pub min_firmware: u8,
}

impl Board {
    const fn new(
        pid: u16,
        name: &'static str,
        onboard_leds: u8,
        pipe_leds: [u8; 2],
        jrgb_slots: u8,
        headers: Headers,
        direct: Direct,
    ) -> Board {
        Board {
            pid,
            name,
            onboard_leds,
            pipe_leds,
            jrgb_slots,
            headers: headers.0,
            onboard_zone: headers.1,
            direct,
            min_firmware: 0,
        }
    }

    const fn min_firmware(self, version: u8) -> Board {
        Board { min_firmware: version, ..self }
    }

    fn has_chain(&self, chain: usize) -> bool {
        self.headers.iter().any(|h| h.slot().chain() == Some(chain))
    }
}

// OpenRGB's zone sets, without their onboard zone, which is the flag
const ZONES_SET0: Headers = (&[Header::JRgb1, Header::JRgb2, Header::JRainbow1, Header::JRainbow2], true);
const ZONES_SET1: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JCorsair], false);
const ZONES_SET2: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2], true);
const ZONES_SET3: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JCorsair, Header::JPipe1], true);
const ZONES_SET5: Headers = (&[Header::JRgb1, Header::JRainbow1], false);
const ZONES_SET6: Headers = (&[Header::JRainbow1], false);
const ZONES_SET7: Headers = (&[Header::JRgb1, Header::JRgb2, Header::JRainbow1, Header::JRainbow2, Header::JPipe1], true);
const ZONES_SET8: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JCorsair, Header::JPipe1, Header::JPipe2], false);
const ZONES_SET9: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JCorsair, Header::JPipe1], false);
const ZONES_SET10: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JRainbow3], false);
const ZONES_SET11: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2], false);
const ZONES_SET12: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JRainbow3, Header::JPipe1], true);
const ZONES_SET13: Headers = (&[Header::JRgb1, Header::JRgb2, Header::JRainbow1, Header::JRainbow2], false);
const ZONES_SET14: Headers = (&[Header::JRainbow1, Header::JRainbow2], false);
const ZONES_SET15: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JRainbow3, Header::JPipe1, Header::JPipe2], true);
const ZONES_SET16: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JRainbow3, Header::JPipe1, Header::JPipe2], false);
const ZONES_SET17: Headers = (&[Header::JRgb1, Header::JRgb2, Header::JRainbow1, Header::JRainbow2, Header::JPipe1], false);
const ZONES_SET18: Headers = (&[Header::JRgb1, Header::JRainbow1, Header::JRainbow2, Header::JRainbow3, Header::JPipe1], false);
const ZONES_SET19: Headers = (&[Header::JRainbow1, Header::JRainbow2, Header::JRainbow3], false);
const ZONES_SET20: Headers = (&[Header::JRgb1], false);
const ZONES_SET21: Headers = (&[Header::JRgb1, Header::JRgb2, Header::JRainbow1, Header::JRainbow2, Header::JCorsair, Header::JPipe1, Header::JPipe2], true);
/// OpenRGB lists no onboard zone for the Z790I EDGE; ours keeps its
/// "Onboard LEDs" card, which presets already name.
const Z790I_EDGE: Headers = (&[Header::JRainbow1], true);

/// Unknown PIDs still work through the "All Zones" card alone. Generated
/// from OpenRGB's MSI 185-byte board table, except the common PID 0x0076,
/// which hides the board's own PID in the USB serial number.
pub const BOARDS: &[Board] = &[
    Board::new(0x7B93, "MSI MPG X570 GAMING PRO CARBON WIFI", 6, [1, 0], 1, ZONES_SET3, Direct::ZoneBased),
    Board::new(0x7C34, "MSI MEG X570 GODLIKE", 0, [1, 1], 1, ZONES_SET8, Direct::ZoneBased),
    Board::new(0x7C35, "MSI MEG X570 ACE", 0, [1, 0], 1, ZONES_SET9, Direct::ZoneBased),
    Board::new(0x7C36, "MSI PRESTIGE X570 CREATION", 6, [1, 0], 1, ZONES_SET3, Direct::ZoneBased),
    Board::new(0x7C37, "MSI MPG X570 GAMING PLUS", 6, [0, 0], 2, ZONES_SET0, Direct::ZoneBased),
    Board::new(0x7C56, "MSI MPG B550 GAMING PLUS", 6, [0, 0], 1, ZONES_SET2, Direct::PerLed).min_firmware(6),
    Board::new(0x7C59, "MSI CREATOR TRX40", 0, [8, 0], 1, ZONES_SET9, Direct::Disabled),
    Board::new(0x7C60, "MSI TRX40-A PRO", 6, [0, 0], 1, ZONES_SET1, Direct::PerLed),
    Board::new(0x7C67, "MSI MAG B365M MORTAR", 6, [0, 0], 1, ZONES_SET5, Direct::PerLed),
    Board::new(0x7C71, "MSI MEG Z490 ACE", 6, [6, 0], 1, ZONES_SET3, Direct::PerLed),
    Board::new(0x7C73, "MSI MPG Z490 GAMING CARBON WIFI", 6, [4, 0], 1, ZONES_SET3, Direct::PerLed),
    Board::new(0x7C75, "MSI MPG Z490 GAMING PLUS", 6, [0, 0], 1, ZONES_SET2, Direct::PerLed),
    Board::new(0x7C76, "MSI MPG Z490M GAMING EDGE", 6, [0, 0], 2, ZONES_SET0, Direct::Disabled),
    Board::new(0x7C77, "MSI MEG Z490I UNIFY", 0, [0, 0], 0, ZONES_SET14, Direct::PerLed),
    Board::new(0x7C79, "MSI MPG Z490 GAMING EDGE WIFI", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7C80, "MSI MAG Z490 TOMAHAWK", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7C02, "MSI MAG B450 TOMAHAWK MAX", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7C81, "MSI MAG B460 TOMAHAWK", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7C82, "MSI MAG B460M MORTAR WIFI", 6, [0, 0], 1, ZONES_SET5, Direct::PerLed),
    Board::new(0x7C83, "MSI B460M PRO-VDH WIFI", 6, [0, 0], 1, ZONES_SET5, Direct::Disabled),
    Board::new(0x7C84, "MSI MAG X570 TOMAHAWK WIFI", 6, [0, 0], 2, ZONES_SET0, Direct::ZoneBased),
    Board::new(0x7C86, "MSI MPG B460I GAMING EDGE", 6, [0, 0], 1, ZONES_SET5, Direct::Disabled),
    Board::new(0x7C87, "MSI B450M BAZOOKA MAX WIFI", 6, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7C90, "MSI MPG B550 GAMING CARBON WIFI", 6, [4, 0], 1, ZONES_SET3, Direct::PerLed),
    Board::new(0x7C91, "MSI MAG B550 TOMAHAWK", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7C92, "MSI MPG B550I GAMING EDGE WIFI", 6, [0, 0], 0, ZONES_SET6, Direct::PerLed),
    Board::new(0x7C94, "MSI MAG B550M MORTAR", 6, [0, 0], 1, ZONES_SET11, Direct::PerLed),
    Board::new(0x7C95, "MSI B550M PRO-VDH WIFI", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7C98, "MSI Z490 PLUS", 6, [0, 0], 1, ZONES_SET5, Direct::PerLed),
    Board::new(0x7D03, "MSI MPG Z590 GODLIKE", 0, [15, 18], 1, ZONES_SET8, Direct::PerLed),
    Board::new(0x7D06, "MSI MPG Z590 GAMING FORCE", 4, [4, 0], 1, ZONES_SET3, Direct::PerLed),
    Board::new(0x7D07, "MSI MPG Z590 GAMING EDGE WIFI", 4, [5, 0], 2, ZONES_SET7, Direct::PerLed),
    Board::new(0x7D08, "MSI MAG Z590 TOMAHAWK", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7D09, "MSI Z590-A PRO WIFI", 6, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D13, "MSI MEG B550 UNIFY", 6, [0, 0], 1, ZONES_SET1, Direct::PerLed),
    Board::new(0x7D14, "MSI A520M PRO", 6, [0, 0], 1, ZONES_SET5, Direct::PerLed),
    Board::new(0x7D15, "MSI MAG B560 TOMAHAWK WIFI", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7D17, "MSI MAG B560M MORTAR", 6, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D18, "MSI MAG B560M PRO-VDH", 6, [0, 0], 2, ZONES_SET5, Direct::PerLed),
    Board::new(0x7D19, "MSI MPG B560I GAMING EDGE WIFI", 6, [0, 0], 2, ZONES_SET5, Direct::PerLed),
    Board::new(0x7D20, "MSI MAG B560M PRO", 6, [0, 0], 2, ZONES_SET5, Direct::PerLed),
    Board::new(0x7D25, "MSI PRO Z690-A WIFI DDR4", 6, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D27, "MSI MEG Z690 ACE", 6, [0, 0], 2, ZONES_SET1, Direct::PerLed),
    Board::new(0x7D28, "MSI MEG Z690 UNIFY-X", 6, [0, 0], 1, ZONES_SET1, Direct::PerLed),
    Board::new(0x7D29, "MSI MEG Z690I UNIFY", 6, [0, 0], 0, ZONES_SET6, Direct::PerLed),
    Board::new(0x7D30, "MSI MPG Z690 CARBON WIFI", 6, [6, 0], 2, ZONES_SET3, Direct::PerLed),
    Board::new(0x7D31, "MSI MPG EDGE WIFI DDR4", 4, [8, 0], 2, ZONES_SET12, Direct::PerLed),
    Board::new(0x7D32, "MSI MAG Z690 TOMAHAWK WIFI DDR4", 1, [0, 0], 1, ZONES_SET10, Direct::PerLed),
    Board::new(0x7D33, "MSI PRO Z790-VC WIFI", 6, [0, 0], 2, ZONES_SET5, Direct::PerLed),
    Board::new(0x7D36, "MSI PRO Z690-P DDR4", 6, [0, 0], 2, ZONES_SET5, Direct::PerLed),
    Board::new(0x7D37, "MSI PRO B760M-VC WIFI (MS-7D37)", 6, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D38, "MSI MEG Z590 UNIFY-X", 0, [0, 0], 1, ZONES_SET1, Direct::PerLed),
    Board::new(0x7D40, "MSI MPG B760i EDGE WIFI DDR4", 0, [0, 0], 1, ZONES_SET5, Direct::PerLed),
    Board::new(0x7D41, "MSI MAG B660M TOMAHAWK WIFI DDR4", 6, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7D42, "MSI MAG B660 MORTAR WIFI DDR4", 6, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D43, "MSI PRO B660M-A WIFI DDR4", 0, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D46, "MSI PRO H610M-G DDR4", 0, [1, 1], 0, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D50, "MSI MEG X570S ACE MAX", 6, [12, 0], 1, ZONES_SET3, Direct::PerLed),
    Board::new(0x7D51, "MSI MEG X570S UNIFY-X MAX", 6, [0, 0], 2, ZONES_SET1, Direct::PerLed),
    Board::new(0x7D52, "MSI MPG X570S CARBON EK X", 6, [14, 0], 1, ZONES_SET3, Direct::PerLed),
    Board::new(0x7D53, "MSI MPG X570S EDGE MAX WIFI", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7D54, "MSI MAG X570S TOMAHAWK MAX WIFI", 6, [0, 0], 2, ZONES_SET0, Direct::PerLed),
    Board::new(0x7D59, "MSI PRO B660-A DDR4", 0, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D67, "MSI PRO X670-P WIFI", 0, [0, 0], 1, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D69, "MSI MEG X670E ACE", 9, [2, 4], 1, ZONES_SET15, Direct::PerLed),
    Board::new(0x7D70, "MSI MPG X670E Carbon WIFI", 0, [6, 0], 1, ZONES_SET9, Direct::PerLed),
    Board::new(0x7D73, "MSI MPG B650I EDGE WIFI", 1, [0, 0], 0, ZONES_SET6, Direct::PerLed),
    Board::new(0x7D74, "MSI MPG B650 CARBON WIFI", 0, [6, 0], 1, ZONES_SET18, Direct::PerLed),
    Board::new(0x7D75, "MSI MAG B650 TOMAHAWK WIFI", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7D76, "MSI MAG B650M MORTAR WIFI", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7D77, "MSI PRO B650M-A WIFI", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7D78, "MSI PRO B650-P WIFI", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7D86, "MSI MEG Z790 ACE", 0, [18, 4], 1, ZONES_SET16, Direct::PerLed),
    Board::new(0x7D88, "MSI MPG Z790-S WIFI", 0, [0, 0], 1, ZONES_SET20, Direct::PerLed),
    Board::new(0x7D89, "MSI MPG Z790 CARBON WIFI", 0, [6, 0], 1, ZONES_SET18, Direct::PerLed),
    Board::new(0x7D90, "MSI B760M BOMBER DDR4", 0, [0, 0], 1, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D91, "MSI MAG Z790 TOMAHAWK WIFI", 1, [0, 0], 1, ZONES_SET10, Direct::PerLed),
    Board::new(0x7D93, "MSI Z790 GAMING PRO WIFI", 6, [0, 0], 1, ZONES_SET2, Direct::PerLed),
    Board::new(0x7D96, "MSI MAG B760 TOMAHAWK WIFI DDR5", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7D97, "MSI MAG B660 MORTAR MAX WIFI DDR4", 6, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D98, "MSI B760 (MS-7D98)", 0, [0, 0], 1, ZONES_SET11, Direct::PerLed),
    Board::new(0x7D99, "MSI PRO B760M-A WIFI DDR4", 6, [0, 0], 1, ZONES_SET11, Direct::PerLed),
    Board::new(0x7E01, "MSI MAG B760M MORTAR MAX", 0, [0, 0], 1, ZONES_SET11, Direct::PerLed),
    Board::new(0x7E03, "MSI MPG Z790I EDGE WIFI", 6, [0, 0], 0, Z790I_EDGE, Direct::PerLed),
    Board::new(0x7E06, "MSI PRO Z790-P WIFI DDR4", 0, [0, 0], 2, ZONES_SET11, Direct::PerLed),
    Board::new(0x7E07, "MSI PRO Z790-A WIFI DDR4", 0, [0, 0], 2, ZONES_SET10, Direct::PerLed),
    Board::new(0x7E09, "MSI B650M PROJECT ZERO", 0, [0, 0], 0, ZONES_SET19, Direct::PerLed),
    Board::new(0x7E10, "MSI MPG B650 EDGE WIFI", 0, [6, 0], 2, ZONES_SET17, Direct::PerLed),
    Board::new(0x7E12, "MSI MAG X670E TOMAHAWK WIFI", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7E16, "MSI X670E GAMING PLUS WIFI", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7E24, "MSI B650M GAMING PLUS WIFI", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7E25, "MSI MAG Z790 TOMAHAWK MAX WIFI", 1, [0, 0], 1, ZONES_SET10, Direct::PerLed),
    Board::new(0x7E26, "MSI B650 GAMING PLUS WIFI", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7E27, "MSI PRO B650M-P", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
    Board::new(0x7E28, "MSI PRO A620M-B (MS-7E28)", 6, [0, 0], 2, ZONES_SET21, Direct::ZoneBased),
    Board::new(0x7E30, "MSI B650M GAMING WIFI (MS-7E30)", 0, [0, 0], 2, ZONES_SET13, Direct::PerLed),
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

/// The controller's APROM firmware version, as OpenRGB reads it.
fn firmware_version(dev: &mut dyn HidTransport) -> Option<u8> {
    let mut request = [0xCCu8; 64];
    request[..2].copy_from_slice(&[0x01, 0xB0]);
    dev.write(&request).ok()?;
    dev.read(64, 1000).ok()?.get(2).copied()
}

/// One frame of direct mode, header by header.
struct LedFrame {
    onboard: Vec<Rgb>,
    pipes: [Vec<Rgb>; 2],
    /// JRGB1, then JRGB2, as many as the board has slots for.
    jrgb: Vec<Rgb>,
    /// JRAINBOW1, JRAINBOW2, then JRAINBOW3 or JCORSAIR.
    chains: [Vec<Rgb>; 3],
}

pub struct Msi {
    dev: Box<dyn HidTransport>,
    pid: u16,
    name: String,
    known: Option<&'static Board>,
    /// PIDs from [`MIXED_MODE_PID`] on keep JRGB2 elsewhere.
    mixed: bool,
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
        let mut known = board(pid);
        if let Some(b) = known.filter(|b| b.min_firmware > 0) {
            let version = firmware_version(dev.as_mut());
            if version.is_none_or(|v| v < b.min_firmware) {
                log::warn!(
                    "MSI: {} needs firmware {} or later (found {version:?}); only \"All Zones\" is offered",
                    b.name,
                    b.min_firmware
                );
                known = None;
            }
        }
        let name = known.map_or_else(|| format!("MSI Mystic Light (0x{pid:04X})"), |b| b.name.to_string());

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

        let per_led = known.is_some_and(|b| b.direct == Direct::PerLed);
        let mut zones = Vec::new();
        let mut targets = Vec::new();
        if state[0] == REPORT_ID {
            zones.push(Zone::all(0, "All Zones"));
            targets.push(Target::Everything);
            if known.is_some_and(|b| b.onboard_zone) {
                zones.push(Zone::new(1, "Onboard LEDs"));
                targets.push(Target::Onboard);
            }
            for &header in known.map_or(&[][..], |b| b.headers) {
                let mut zone = Zone::new(header.zone_id(), header.label());
                if let Some(chain) = header.slot().chain().filter(|_| per_led) {
                    zone = zone.addressable(CHAIN_MAX_LEDS[chain]);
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
            known,
            mixed: pid >= MIXED_MODE_PID,
            direct: None,
            state,
            zones,
            targets,
            mode: Mode::Static,
            speed: 1,
            correction: Correction::default(),
        })
    }

    fn onboard_leds(&self) -> u8 {
        self.known.map_or(0, |b| b.onboard_leds)
    }

    fn per_led(&self) -> bool {
        self.known.is_some_and(|b| b.direct == Direct::PerLed)
    }

    /// A known board without an onboard zone: OpenRGB mirrors JRGB and the
    /// pipes into its onboard block.
    fn onboard_mirrors_headers(&self) -> bool {
        self.known.is_some_and(|b| !b.onboard_zone)
    }

    /// Write one zone block of the state report.
    fn set_slot(&mut self, slot: Slot, mode: Mode, [r, g, b]: Rgb) {
        let at = slot.offset(self.mixed);
        // Colour-flag bit 7 selects the user colour instead of the rainbow
        let mut color_flags = if mode == Mode::Rainbow { 0x00 } else { 0x80 };
        if slot == Slot::Onboard {
            color_flags |= SYNC_ONBOARD; // the individual onboard LEDs follow this one
        }

        self.state[at] = mode_value(mode);
        self.state[at + 1..at + 4].copy_from_slice(&[r, g, b]);
        self.state[at + 4] = ((BRIGHTNESS & 0x1F) << 2) | (self.speed & 0x03);
        self.state[at + 5..at + 8].copy_from_slice(&[r, g, b]); // second colour
        self.state[at + 8] = color_flags;
        self.state[at + 9] = if slot == Slot::JRainbow3 { 0x04 } else { 0x00 };
        if slot.is_rainbow_header() {
            self.state[at + 10] = 100;
        }

        if slot.drives_onboard() && self.onboard_mirrors_headers() {
            let on = Slot::Onboard.offset(self.mixed);
            self.state[on] = mode_value(mode);
            self.state[on + 1..on + 4].copy_from_slice(&[r, g, b]);
            self.state[on + 5..on + 8].copy_from_slice(&[r, g, b]);
            self.state[on + 8] |= SYNC_ONBOARD;
            self.state[on + 9] = 0x00;
            // Animated effects past Lightning keep JRGB and the pipes in
            // step with the onboard block
            if mode_value(mode) > MODE_LIGHTNING {
                self.state[on + 4] |= SYNC_JRGB;
                self.state[on + 8] |= SYNC_PIPES;
            } else {
                self.state[on + 4] &= !SYNC_JRGB;
                self.state[on + 8] &= !SYNC_PIPES;
            }
        }
    }

    fn onboard_slots(&self) -> impl Iterator<Item = Slot> {
        std::iter::once(Slot::Onboard).chain((1..=self.onboard_leds().min(9)).map(Slot::OnboardLed))
    }

    /// The blocks "All Zones" covers.
    fn every_slot(&self) -> Vec<Slot> {
        let mut slots: Vec<Slot> = self.onboard_slots().collect();
        slots.extend([Slot::JRgb1, Slot::JRgb2, Slot::JPipe1, Slot::JPipe2, Slot::JRainbow1, Slot::JRainbow2]);
        // The JCORSAIR block only where the board has a header on it
        let corsair = self.known.and_then(|b| b.headers.iter().find(|h| matches!(h, Header::JRainbow3 | Header::JCorsair)));
        slots.extend(corsair.map(|h| h.slot()));
        slots
    }

    fn set_target(&mut self, target: Target, mode: Mode, color: Rgb) {
        let slots: Vec<Slot> = match target {
            Target::Everything => self.every_slot(),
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

    fn has_chain(&self, chain: usize) -> bool {
        self.known.is_some_and(|b| b.has_chain(chain))
    }

    /// The 0x52 report that switches the board to direct mode. `shared`
    /// puts every LED in one 0x53 report; otherwise each chain takes a
    /// report of its own. Values are OpenRGB's.
    fn direct_mode_report(&self, shared: bool) -> Vec<u8> {
        let mut report = vec![0u8; PACKET_SIZE];
        report[0] = REPORT_ID;
        // Every block starts out static and dark, rainbow headers with 100
        // LEDs, JCORSAIR with its fan flags at 40
        for (_, at) in STATE_BLOCKS {
            report[at] = MODE_STATIC;
        }
        report[Slot::JRainbow1.offset(false) + 10] = 100;
        report[Slot::JRainbow2.offset(false) + 10] = 100;
        let corsair = CORSAIR_BLOCK;
        report[corsair + 4] = 40;

        // Speed-and-brightness and colour flags of each block
        let mut flags = |at: usize, speed_brightness: u8, color: u8| {
            report[at + 4] = speed_brightness;
            report[at + 8] = color;
        };
        flags(Slot::JRgb1.offset(false), 0x08, 0x80);
        flags(Slot::JPipe1.offset(false), 0x2A, 0x80);
        flags(Slot::JPipe2.offset(false), 0x2A, 0x80);
        flags(Slot::JRainbow1.offset(false), 0x29, 0x80);
        flags(Slot::JRainbow2.offset(false), 0x29, 0x80);
        flags(64, 0x28, 0x80); // JCORSAIR outer LL120
        // The onboard block leads: direct effect, synced with JRGB (bit 7)
        // and with the onboard LEDs and pipes, plus the rainbow headers
        // and JCORSAIR when one report carries them
        let onboard_sync = if shared { 0xBF } else { 0xB1 };
        flags(Slot::Onboard.offset(false), 0x29 | SYNC_JRGB, onboard_sync);
        for n in 1..=9 {
            flags(Slot::OnboardLed(n).offset(false), 0x28, 0x80);
        }
        flags(Slot::JRgb2.offset(false), 0x2A, 0x80);
        report[Slot::Onboard.offset(false)] = MODE_DIRECT;

        report[corsair + 4] = 0x29;
        report[corsair + 5] = 0x00;
        report[corsair + 8] = 0x82;
        report[corsair + 10] = 0x78;

        let rainbows = [Slot::JRainbow1, Slot::JRainbow2];
        if shared {
            for slot in rainbows {
                report[slot.offset(false)] = MODE_STATIC;
                report[slot.offset(false) + 10] = SHARED_WINDOWS[0] as u8;
            }
            report[corsair] = MODE_STATIC;
            report[corsair + 10] = SHARED_WINDOWS[2] as u8;
        } else {
            for (chain, slot) in rainbows.into_iter().enumerate() {
                if self.has_chain(chain) {
                    report[slot.offset(false)] = MODE_DIRECT;
                    report[slot.offset(false) + 10] = CHAIN_MAX_LEDS[chain] as u8;
                } else {
                    report[slot.offset(false) + 10] = SHARED_WINDOWS[chain] as u8;
                }
            }
            if self.has_chain(2) {
                report[corsair] = MODE_DIRECT;
                report[corsair + 10] = CHAIN_MAX_LEDS[2] as u8;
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

    /// The report that carries the onboard LEDs, pipes and JRGB headers,
    /// and in shared mode the chains after them.
    fn shared_report(frame: &LedFrame, shared: bool) -> Vec<u8> {
        let mut leds: Vec<Rgb> = frame.onboard.clone();
        leds.extend(frame.pipes.iter().flatten());
        leds.extend(&frame.jrgb);
        if shared {
            for (chain, colors) in frame.chains.iter().enumerate() {
                let mut window = colors.clone();
                window.resize(SHARED_WINDOWS[chain], [0, 0, 0]);
                leds.extend(window);
            }
        }
        Self::led_report([MODE_DIRECT, 0x06, 0x00, 0x00], leds.into_iter().enumerate())
    }

    /// Lay `zones` and then `leds` out header by header.
    fn led_frame(&self, zones: &[ZoneWrite], leds: &[LedWrite], shared: bool) -> LedFrame {
        let board = self.known.expect("direct mode is only offered on known boards");
        let chain_len = |chain: usize| {
            if shared {
                SHARED_WINDOWS[chain]
            } else {
                usize::from(CHAIN_MAX_LEDS[chain])
            }
        };
        let dark = |n: usize| vec![[0, 0, 0]; n];
        let mut frame = LedFrame {
            onboard: dark(usize::from(board.onboard_leds)),
            pipes: board.pipe_leds.map(|n| dark(usize::from(n))),
            jrgb: dark(usize::from(board.jrgb_slots)),
            chains: [dark(chain_len(0)), dark(chain_len(1)), dark(chain_len(2))],
        };
        let fill = |frame: &mut LedFrame, slot: Slot, color: Rgb| match slot {
            Slot::JRgb1 | Slot::JRgb2 => {
                let index = usize::from(slot == Slot::JRgb2);
                if let Some(led) = frame.jrgb.get_mut(index) {
                    *led = color;
                }
            }
            Slot::JPipe1 => frame.pipes[0].fill(color),
            Slot::JPipe2 => frame.pipes[1].fill(color),
            Slot::JRainbow1 | Slot::JRainbow2 | Slot::JRainbow3 | Slot::JCorsair => {
                if let Some(chain) = slot.chain() {
                    frame.chains[chain].fill(color);
                }
            }
            Slot::Onboard | Slot::OnboardLed(_) => frame.onboard.fill(color),
        };

        for zw in zones {
            let Some(index) = self.zones.iter().position(|z| z.id == zw.zone) else {
                continue;
            };
            let color = zw.color.map_or([0, 0, 0], |c| self.correction.apply(c));
            let slots = match self.targets[index] {
                Target::Everything => self.every_slot(),
                Target::Onboard => vec![Slot::Onboard],
                Target::Single(slot) => vec![slot],
            };
            for slot in slots {
                fill(&mut frame, slot, color);
            }
        }

        for lw in leds {
            let Some(index) = self.zones.iter().position(|z| z.id == lw.zone) else {
                continue;
            };
            let Target::Single(slot) = self.targets[index] else {
                continue;
            };
            let Some(chain) = slot.chain() else {
                continue;
            };
            let target = &mut frame.chains[chain];
            let len = target.len();
            target.clear();
            target.extend(lw.leds.iter().map(|&c| self.correction.apply(c)).take(len));
            target.resize(len, [0, 0, 0]);
        }
        frame
    }

    /// Whether every chain in `leds` fits its window of the shared report.
    fn fits_shared(&self, leds: &[LedWrite]) -> bool {
        leds.iter().all(|lw| {
            let chain = self
                .zones
                .iter()
                .position(|z| z.id == lw.zone)
                .and_then(|index| match self.targets[index] {
                    Target::Single(slot) => slot.chain(),
                    _ => None,
                });
            chain.is_none_or(|chain| lw.leds.len() <= SHARED_WINDOWS[chain])
        })
    }
}

impl Controller for Msi {
    fn facts(&self) -> Vec<(&'static str, String)> {
        vec![
            ("PID", format!("0x{:04X}", self.pid)),
            ("Onboard LEDs", self.onboard_leds().to_string()),
            ("Per-LED", if self.per_led() { "yes" } else { "no" }.to_string()),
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
        if self.mixed {
            text.push_str("  (mixed layout: JRGB2 is the ONBOARD_6 block, onboard LED 6 the J_CORSAIR_OUT block)\n");
        }
        text.push_str(&format!(
            "Board: {}, per-LED: {}, direct mode: {}\n",
            self.known.map_or("not in the board table", |b| b.name),
            match self.known.map(|b| b.direct) {
                Some(Direct::PerLed) => "supported",
                Some(Direct::ZoneBased) => "zone-based only (not used)",
                Some(Direct::Disabled) | None => "no",
            },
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
        if self.per_led() {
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
        if !self.per_led() {
            return Err(Error::Unsupported("per-LED colours"));
        }
        let shared = self.fits_shared(leds);
        if self.direct != Some(shared) {
            let report = self.direct_mode_report(shared);
            self.dev.send_feature_report(&report)?;
            self.direct = Some(shared);
        }

        let frame = self.led_frame(zones, leds, shared);
        if !shared {
            for (chain, header) in CHAIN_REPORT_HEADERS.into_iter().enumerate() {
                if !self.has_chain(chain) {
                    continue;
                }
                let report = Self::led_report(header, frame.chains[chain].iter().copied().enumerate());
                self.dev.send_feature_report(&report)?;
                sleep(HEADER_REPORT_GAP);
            }
        }
        let report = Self::shared_report(&frame, shared);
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
        /// What an input report read returns (the firmware version reply).
        reply: Vec<u8>,
        written: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl HidTransport for FakeBoard {
        fn write(&mut self, data: &[u8]) -> Result<()> {
            self.written.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        fn read(&mut self, _: usize, _: i32) -> Result<Vec<u8>> {
            Ok(self.reply.clone())
        }
        fn send_feature_report(&mut self, data: &[u8]) -> Result<()> {
            self.sent.lock().unwrap().push(data.to_vec());
            Ok(())
        }
        fn get_feature_report(&mut self, _: u8, _: usize) -> Result<Vec<u8>> {
            Ok(self.state.clone())
        }
    }

    type Sent = Arc<Mutex<Vec<Vec<u8>>>>;

    fn open(pid: u16) -> (Msi, Sent) {
        let (msi, sent, _) = open_with_firmware(pid, Vec::new());
        (msi, sent)
    }

    /// Open a board whose firmware query answers `reply`; also hands back
    /// the output reports written.
    fn open_with_firmware(pid: u16, reply: Vec<u8>) -> (Msi, Sent, Sent) {
        let mut state = vec![0u8; PACKET_SIZE];
        state[0] = REPORT_ID;
        let sent = Sent::default();
        let written = Sent::default();
        let dev = FakeBoard { state, sent: Arc::clone(&sent), reply, written: Arc::clone(&written) };
        (Msi::new(Box::new(dev), pid).unwrap(), sent, written)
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

        let at = Slot::JRainbow2.offset(true);
        assert_eq!(&report[at..at + 4], &[MODE_STATIC, 10, 20, 30]);
        for other in [Slot::JRgb1, Slot::JRainbow1, Slot::Onboard] {
            let o = other.offset(true);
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

    const GREEN: Rgb = [0, 255, 0];
    const WHITE: Rgb = [255, 255, 255];

    /// (zone id, name, per-LED capacity) of every card.
    fn zone_table(msi: &Msi) -> Vec<(u8, &str, u16)> {
        msi.zones().iter().map(|z| (z.id, z.name.as_str(), z.leds)).collect()
    }

    #[test]
    fn the_board_table_is_openrgbs() {
        assert_eq!(BOARDS.len(), 96);
        let count = |direct| BOARDS.iter().filter(|b| b.direct == direct).count();
        assert_eq!((count(Direct::PerLed), count(Direct::ZoneBased), count(Direct::Disabled)), (85, 7, 4));
        let mut pids: Vec<u16> = BOARDS.iter().map(|b| b.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        assert_eq!(pids.len(), BOARDS.len(), "one entry per PID");
        assert!(board(0x0076).is_none(), "the common PID needs the serial number");
        for b in BOARDS {
            assert!(b.name.starts_with("MSI "), "{}", b.name);
            let prefix = u32::from(b.onboard_leds)
                + u32::from(b.pipe_leds[0])
                + u32::from(b.pipe_leds[1])
                + u32::from(b.jrgb_slots);
            assert!(prefix <= 40, "{} leaves no room for the chains", b.name);
        }
    }

    #[test]
    fn a_godlike_board_gets_pipes_and_jcorsair() {
        let (msi, _) = open(0x7D03);
        assert_eq!(msi.name(), "MSI MPG Z590 GODLIKE");
        assert_eq!(
            zone_table(&msi),
            [
                (0, "All Zones", 0),
                (4, "JRGB1", 0),
                (2, "JRAINBOW1", 200),
                (3, "JRAINBOW2", 240),
                (7, "JCORSAIR", 240),
                (8, "JPIPE1", 0),
                (9, "JPIPE2", 0),
            ]
        );
    }

    #[test]
    fn an_x670e_ace_gets_its_onboard_card_and_jrainbow3() {
        let (msi, _) = open(0x7D69);
        assert_eq!(
            zone_table(&msi),
            [
                (0, "All Zones", 0),
                (1, "Onboard LEDs", 0),
                (4, "JRGB1", 0),
                (2, "JRAINBOW1", 200),
                (3, "JRAINBOW2", 240),
                (6, "JRAINBOW3", 240),
                (8, "JPIPE1", 0),
                (9, "JPIPE2", 0),
            ]
        );
    }

    #[test]
    fn zone_based_boards_get_headers_but_no_gradient() {
        let (msi, _) = open(0x7C37);
        assert_eq!(
            zone_table(&msi),
            [
                (0, "All Zones", 0),
                (1, "Onboard LEDs", 0),
                (4, "JRGB1", 0),
                (5, "JRGB2", 0),
                (2, "JRAINBOW1", 0),
                (3, "JRAINBOW2", 0),
            ]
        );
        assert!(!msi.supported_modes().contains(&Mode::Gradient));
    }

    #[test]
    fn jrgb2_moves_to_the_sixth_onboard_block_from_0x7d03_on() {
        // MAG X570 GAMING PLUS, before mixed mode
        let (mut msi, sent) = open(0x7C37);
        msi.write_zones(&[ZoneWrite::lit(5, RED)]).unwrap();
        let report = sent_reports(&sent).pop().unwrap();
        assert_eq!(&report[174..178], &[MODE_STATIC, 255, 0, 0]);
        assert_eq!(report[134], 0);

        // MAG B760 TOMAHAWK WIFI DDR5, mixed mode
        let (mut msi, sent) = open(0x7D96);
        msi.write_zones(&[ZoneWrite::lit(5, RED)]).unwrap();
        let report = sent_reports(&sent).pop().unwrap();
        assert_eq!(&report[134..138], &[MODE_STATIC, 255, 0, 0]);
        assert_eq!(report[174], 0);
    }

    #[test]
    fn onboard_led_six_lives_in_the_corsair_outer_block_in_mixed_mode() {
        let (mut msi, sent) = open(0x7E03);
        msi.write_zones(&[ZoneWrite::lit(1, BLUE)]).unwrap();
        let report = sent_reports(&sent).pop().unwrap();
        for at in [74, 84, 94, 104, 114, 124, 64] {
            assert_eq!(&report[at..at + 4], &[MODE_STATIC, 0, 0, 255], "block at {at}");
        }
        assert_eq!(report[134], 0, "the JRGB2 block is left alone");
    }

    #[test]
    fn jrgb_also_sets_the_onboard_block_on_boards_without_onboard_zone() {
        let (mut msi, sent) = open(0x7D98);
        msi.write_zones(&[ZoneWrite::lit(4, RED)]).unwrap();
        let report = sent_reports(&sent).pop().unwrap();
        let on = 74;
        assert_eq!(&report[on..on + 4], &[MODE_STATIC, 255, 0, 0]);
        assert_eq!(&report[on + 5..on + 8], &[255, 0, 0]);
        assert_eq!(report[on + 4] & SYNC_JRGB, 0, "static leaves JRGB unsynced");
        assert_eq!((report[on + 8], report[on + 9]), (SYNC_ONBOARD, 0));

        // Past Lightning the onboard block syncs JRGB and the pipes
        msi.set_mode(Mode::Rainbow, 2).unwrap();
        msi.write_zones(&[ZoneWrite::lit(4, RED)]).unwrap();
        let report = sent_reports(&sent).pop().unwrap();
        assert_eq!(report[on], MODE_RAINBOW);
        assert_eq!(report[on + 4] & SYNC_JRGB, SYNC_JRGB);
        assert_eq!(report[on + 8], SYNC_ONBOARD | SYNC_PIPES);

        // A board with an onboard zone keeps the two apart
        let (mut msi, sent) = open(0x7C37);
        msi.write_zones(&[ZoneWrite::lit(4, RED)]).unwrap();
        let report = sent_reports(&sent).pop().unwrap();
        assert!(report[on..on + 10].iter().all(|&b| b == 0));
    }

    #[test]
    fn pipes_jrgb_and_jcorsair_share_one_report_while_they_fit() {
        let (mut msi, sent) = open(0x7D03);
        let fans: Vec<Rgb> = (0..100).map(|i| [i, 1, 2]).collect();
        let zones = [ZoneWrite::lit(8, BLUE), ZoneWrite::lit(9, GREEN), ZoneWrite::lit(4, WHITE)];
        msi.write_leds(&zones, &[LedWrite { zone: 7, leds: fans.clone() }]).unwrap();
        let reports = sent_reports(&sent);
        assert_eq!(reports.len(), 2);

        let enable = &reports[0];
        assert_eq!(enable[82], 0xBF, "full sync");
        assert_eq!((enable[53], enable[57], enable[61], enable[63]), (MODE_STATIC, 0x29, 0x82, 120), "JCORSAIR");

        // 15 + 18 pipe LEDs, one JRGB slot, then 40 + 40 + 120
        let leds = &reports[1];
        assert_eq!(&leds[..5], &[0x53, 0x25, 0x06, 0x00, 0x00]);
        assert!((0..15).all(|n| led(leds, n) == BLUE));
        assert!((15..33).all(|n| led(leds, n) == GREEN));
        assert_eq!(led(leds, 33), WHITE);
        assert!((34..114).all(|n| led(leds, n) == [0, 0, 0]), "JRAINBOW1 and 2 are off");
        assert_eq!((114..214).map(|n| led(leds, n)).collect::<Vec<_>>(), fans);
        assert!((214..LED_SLOTS).all(|n| led(leds, n) == [0, 0, 0]));
    }

    #[test]
    fn a_long_jcorsair_chain_gets_its_own_report() {
        let (mut msi, sent) = open(0x7D03);
        let zones = [ZoneWrite::lit(8, BLUE), ZoneWrite::lit(4, WHITE)];
        msi.write_leds(&zones, &[LedWrite { zone: 7, leds: vec![RED; 130] }]).unwrap();
        let reports = sent_reports(&sent);
        assert_eq!(reports.len(), 5);

        let enable = &reports[0];
        assert_eq!(enable[82], 0xB1, "basic sync only");
        assert_eq!((enable[31], enable[41]), (MODE_DIRECT, 200));
        assert_eq!((enable[42], enable[52]), (MODE_DIRECT, 240));
        assert_eq!((enable[53], enable[63]), (MODE_DIRECT, 240), "JCORSAIR in direct mode");

        assert_eq!(&reports[1][..5], &[0x53, 0x25, 0x04, 0x00, 0x00]);
        assert_eq!(&reports[2][..5], &[0x53, 0x25, 0x04, 0x01, 0x00]);
        assert_eq!(&reports[3][..5], &[0x53, 0x25, 0x05, 0x00, 0x00]);
        assert!((0..130).all(|n| led(&reports[3], n) == RED));
        assert!((130..LED_SLOTS).all(|n| led(&reports[3], n) == [0, 0, 0]));

        let shared = &reports[4];
        assert_eq!(&shared[..5], &[0x53, 0x25, 0x06, 0x00, 0x00]);
        assert!((0..15).all(|n| led(shared, n) == BLUE));
        assert!((15..33).all(|n| led(shared, n) == [0, 0, 0]), "JPIPE2 was not lit");
        assert_eq!(led(shared, 33), WHITE);
        assert!((34..LED_SLOTS).all(|n| led(shared, n) == [0, 0, 0]));
    }

    #[test]
    fn a_board_with_a_minimum_firmware_asks_for_it() {
        // MPG B550 GAMING PLUS needs firmware 6
        let (msi, _, written) = open_with_firmware(0x7C56, vec![0x01, 0xB0, 0x06]);
        assert_eq!(msi.name(), "MSI MPG B550 GAMING PLUS");
        let request = written.lock().unwrap()[0].clone();
        assert_eq!(request.len(), 64);
        assert_eq!(&request[..3], &[0x01, 0xB0, 0xCC]);

        let (old, _, _) = open_with_firmware(0x7C56, vec![0x01, 0xB0, 0x05]);
        assert_eq!(old.name(), "MSI Mystic Light (0x7C56)");
        assert_eq!(zone_names(&old), [(0, "All Zones")]);

        // Other boards are not asked
        let (_, _, written) = open_with_firmware(0x7D98, Vec::new());
        assert!(written.lock().unwrap().is_empty());
    }
}
