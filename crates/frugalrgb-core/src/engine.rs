//! Turns what the user asked for into device writes.
//!
//! [`resolve`] maps the UI's zone cards onto per-device zone states,
//! [`apply`] writes them, and [`run_software`] animates the devices that
//! cannot run an effect in hardware. [`gradients`] lays out per-LED
//! colours for the gradient effect.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::{Controller, DeviceInfo, Error, LedWrite, Mode, Result, Rgb, ZoneWrite};

/// One zone card: a zone of the device at index `device`, its checkbox and
/// its colour. `end` is where the gradient effect fades to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Card {
    pub device: usize,
    pub zone: u8,
    pub enabled: bool,
    pub color: Rgb,
    pub end: Rgb,
}

/// The zone states to write to one device, in write order. Zones in `leds`
/// are lit LED by LED and do not appear in `zones`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevicePlan {
    pub device: usize,
    pub zones: Vec<ZoneWrite>,
    pub leds: Vec<LedWrite>,
}

impl DevicePlan {
    pub fn new(device: usize, zones: Vec<ZoneWrite>) -> Self {
        DevicePlan { device, zones, leds: Vec::new() }
    }
}

/// Turn zone cards into the state to write to each device.
///
/// A checked zone is lit with its colour and an unchecked zone is driven
/// dark, so what the cards show is what the hardware gets. A device with no
/// checked zone at all is left untouched. An "All Zones" card is written
/// first and covers LEDs that have no card of their own; every other zone
/// then gets its own state on top of it.
pub fn resolve(cards: &[Card], devices: &[DeviceInfo]) -> Vec<DevicePlan> {
    let mut plans: Vec<DevicePlan> = Vec::new();
    let mut any_enabled: Vec<bool> = Vec::new();

    for card in cards {
        let slot = match plans.iter().position(|p| p.device == card.device) {
            Some(slot) => slot,
            None => {
                plans.push(DevicePlan::new(card.device, Vec::new()));
                any_enabled.push(false);
                plans.len() - 1
            }
        };
        any_enabled[slot] |= card.enabled;
        plans[slot].zones.push(ZoneWrite {
            zone: card.zone,
            color: card.enabled.then_some(card.color),
        });
    }

    let mut keep = any_enabled.into_iter();
    plans.retain(|_| keep.next().unwrap_or(false));

    for plan in &mut plans {
        let Some(device) = devices.get(plan.device) else {
            continue;
        };
        let is_all = |zone: u8| device.zones.iter().any(|z| z.id == zone && z.is_all);
        // Stable: the all-zones write goes first, the rest keep their order
        plan.zones.sort_by_key(|zw| !is_all(zw.zone));
    }
    plans
}

/// LEDs a gradient spans when the zone's layout is not known.
pub const DEFAULT_RUN: u16 = 40;

/// One device on a header, such as a fan or a pump: a ring of `leds` LEDs
/// in chain order, whose gradient starts at its LED `start` (from 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ring {
    pub leds: u16,
    pub start: u16,
}

impl Ring {
    pub fn new(leds: u16) -> Self {
        Ring { leds, start: 0 }
    }
}

/// `start` mixed towards `end` by `weight`, from 0 to 1.
fn mix(start: Rgb, end: Rgb, weight: f64) -> Rgb {
    let channel = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * weight).round() as u8;
    [channel(start[0], end[0]), channel(start[1], end[1]), channel(start[2], end[2])]
}

/// One colour per LED of a header: every ring of `layout`, in chain order,
/// fades from `start` at its start LED to `end` on the opposite side and
/// back, so it closes without a seam. An empty layout is one ring of
/// [`DEFAULT_RUN`] LEDs, or of the whole zone when it is shorter. LEDs past
/// `capacity` are dropped.
pub fn gradient(start: Rgb, end: Rgb, layout: &[Ring], capacity: usize) -> Vec<Rgb> {
    let default = [Ring::new(DEFAULT_RUN.min(u16::try_from(capacity).unwrap_or(u16::MAX)))];
    let rings = if layout.is_empty() { &default[..] } else { layout };
    let mut leds = Vec::new();
    for ring in rings {
        for i in 0..ring.leds {
            // Steps round the ring from the start LED: halfway is the end
            let step = (i + ring.leds - ring.start % ring.leds) % ring.leds;
            let position = f64::from(step) / f64::from(ring.leds);
            leds.push(mix(start, end, 1.0 - (2.0 * position - 1.0).abs()));
        }
    }
    leds.truncate(capacity);
    leds
}

/// One colour per LED of a strip of `leds` built-in LEDs: `start` on the
/// first, `end` on the last.
pub fn strip_gradient(start: Rgb, end: Rgb, leds: usize) -> Vec<Rgb> {
    let last = leds.saturating_sub(1).max(1) as f64;
    (0..leds).map(|i| mix(start, end, i as f64 / last)).collect()
}

/// Turn resolved plans into gradient plans: every lit zone that can take
/// per-LED colours moves from `zones` to `leds`, with a gradient from its
/// card's colour to its end colour: [`strip_gradient`] on a strip, a
/// [`gradient`] over `layout(device, zone)` on a header. A lit blend zone
/// stays in `zones`, with the colour halfway between the two.
pub fn gradients(
    plans: &mut [DevicePlan],
    cards: &[Card],
    devices: &[DeviceInfo],
    layout: impl Fn(usize, u8) -> Vec<Ring>,
) {
    for plan in plans {
        let Some(device) = devices.get(plan.device) else {
            continue;
        };
        let mut uniform = Vec::new();
        for zw in plan.zones.drain(..) {
            let zone = device.zones.iter().find(|z| z.id == zw.zone);
            let capacity = zone.map_or(0, |z| usize::from(z.leds));
            let card = cards.iter().find(|c| c.device == plan.device && c.zone == zw.zone);
            match (zw.color, card, zone) {
                (Some(color), Some(card), Some(zone)) if capacity > 0 => {
                    let leds = if zone.strip {
                        strip_gradient(color, card.end, capacity)
                    } else {
                        gradient(color, card.end, &layout(plan.device, zw.zone), capacity)
                    };
                    plan.leds.push(LedWrite { zone: zw.zone, leds });
                }
                (Some(color), Some(card), Some(zone)) if zone.blend => {
                    uniform.push(ZoneWrite::lit(zw.zone, mix(color, card.end, 0.5)));
                }
                _ => uniform.push(zw),
            }
        }
        plan.zones = uniform;
    }
}

/// The speed slider (0.2 to 3.0) as the 0-5 step devices take.
fn speed_step(speed: f64) -> u8 {
    speed.clamp(0.0, 5.0) as u8
}

/// Set `mode` on every planned device and write its zones. Devices are
/// independent: one failing does not stop the others. Returns the failures.
pub fn apply(
    controllers: &mut [Box<dyn Controller>],
    mode: Mode,
    speed: f64,
    plans: &[DevicePlan],
) -> Vec<(usize, Error)> {
    let mut failures = Vec::new();
    for plan in plans {
        let Some(ctrl) = controllers.get_mut(plan.device) else {
            continue;
        };
        let written = if plan.leds.is_empty() {
            // Without per-LED zones a gradient is the zones' own colours
            let mode = if mode == Mode::Gradient { Mode::Static } else { mode };
            ctrl.apply(mode, speed_step(speed), &plan.zones)
        } else {
            ctrl.write_leds(&plan.zones, &plan.leds)
        };
        if let Err(e) = written {
            log::warn!("Failed to apply {} on {}: {e}", mode.effect_name(), ctrl.name());
            failures.push((plan.device, e));
        }
    }
    failures
}

/// Switch every zone of every device off.
pub fn turn_off(controllers: &mut [Box<dyn Controller>]) -> Vec<(usize, Error)> {
    let plans: Vec<DevicePlan> = controllers
        .iter()
        .enumerate()
        .map(|(device, ctrl)| {
            DevicePlan::new(device, ctrl.zones().iter().map(|z| ZoneWrite::lit(z.id, [0, 0, 0])).collect())
        })
        .collect();
    apply(controllers, Mode::Off, 1.0, &plans)
}

/// The colours [`test_colors`] shows, in order.
pub const TEST_COLORS: [(&str, Rgb); 4] =
    [("Red", [255, 0, 0]), ("Green", [0, 255, 0]), ("Blue", [0, 0, 255]), ("White", [255, 255, 255])];

/// Light every LED of a device in red, green, blue and white, `hold` each,
/// so that the user can see whether the device answers at all and whether
/// its colour channels are in the right order. `on_step` gets the name of
/// the colour about to be shown.
pub fn test_colors(ctrl: &mut dyn Controller, hold: Duration, mut on_step: impl FnMut(&str)) -> Result<()> {
    let zones = ctrl.zones();
    let targets: Vec<u8> = match zones.iter().find(|z| z.is_all) {
        Some(all) => vec![all.id],
        None => zones.iter().map(|z| z.id).collect(),
    };
    for (label, color) in TEST_COLORS {
        on_step(label);
        let writes: Vec<ZoneWrite> = targets.iter().map(|&zone| ZoneWrite::lit(zone, color)).collect();
        ctrl.apply(Mode::Static, 1, &writes)?;
        sleep(hold);
    }
    Ok(())
}

/// The plans whose device cannot animate `mode` itself and therefore needs
/// [`run_software`]. Streaming frames to a device that runs the effect in
/// hardware would fight its own animation.
pub fn software_plans(
    controllers: &[Box<dyn Controller>],
    mode: Mode,
    plans: &[DevicePlan],
) -> Vec<DevicePlan> {
    if !mode.is_animated() {
        return Vec::new();
    }
    plans
        .iter()
        .filter(|p| controllers.get(p.device).is_some_and(|c| !c.hardware_animates(mode)))
        .cloned()
        .collect()
}

const FRAME_TIME: f64 = 1.0 / 30.0;

/// The colour a lit zone shows `t` effect-seconds into `mode`.
pub fn frame_color(mode: Mode, t: f64, base: Rgb) -> Rgb {
    match mode {
        Mode::Breathing => {
            let brightness = ((t * 2.0).sin() + 1.0) / 2.0;
            base.map(|v| (f64::from(v) * brightness) as u8)
        }
        Mode::ColorCycle => hue_to_rgb((t * 0.1).rem_euclid(1.0)),
        Mode::Rainbow => hue_to_rgb((t * 0.05).rem_euclid(1.0)),
        Mode::Strobe => {
            if (t * 4.0) as u64 % 2 == 0 {
                base
            } else {
                [0, 0, 0]
            }
        }
        Mode::Off | Mode::Static | Mode::Gradient => base,
    }
}

/// Fully saturated, full-value HSV to RGB.
fn hue_to_rgb(hue: f64) -> Rgb {
    let sector = (hue * 6.0) as u32;
    let rising = hue * 6.0 - f64::from(sector);
    let falling = 1.0 - rising;
    let (r, g, b) = match sector % 6 {
        0 => (1.0, rising, 0.0),
        1 => (falling, 1.0, 0.0),
        2 => (0.0, 1.0, rising),
        3 => (0.0, falling, 1.0),
        4 => (rising, 0.0, 1.0),
        _ => (1.0, 0.0, falling),
    };
    [(r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8]
}

/// Stream frames of `mode` to the planned devices at 30 fps until `stop` is
/// set. Call [`apply`] first so each device is in the right mode. Dark zones
/// stay dark.
pub fn run_software(
    controllers: &mut [Box<dyn Controller>],
    mode: Mode,
    speed: f64,
    plans: &[DevicePlan],
    stop: &AtomicBool,
) {
    let mut t = 0.0_f64;
    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();

        for plan in plans {
            let Some(ctrl) = controllers.get_mut(plan.device) else {
                continue;
            };
            let frame: Vec<ZoneWrite> = plan
                .zones
                .iter()
                .map(|zw| ZoneWrite {
                    zone: zw.zone,
                    color: zw.color.map(|base| frame_color(mode, t, base)),
                })
                .collect();
            // A dropped frame is replaced by the next one 33 ms later
            let _ = ctrl.write_zones(&frame);
        }

        t += FRAME_TIME * speed;
        let remaining = FRAME_TIME - started.elapsed().as_secs_f64();
        if remaining > 0.0 {
            sleep(Duration::from_secs_f64(remaining));
        }
    }
}
