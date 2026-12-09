//! The zone resolver, the apply path and the software animation maths.

use std::sync::{Arc, Mutex};

use frugalrgb_core::engine::{self, Card, DevicePlan, Ring};
use frugalrgb_core::{Controller, Correction, DeviceInfo, LedWrite, Mode, Result, Rgb, Zone, ZoneWrite};

const ORANGE: Rgb = [255, 128, 0];
const BLUE: Rgb = [0, 0, 255];

#[derive(Debug, PartialEq, Clone)]
enum Call {
    Mode(Mode, u8),
    Zones(Vec<ZoneWrite>),
    Leds(Vec<ZoneWrite>, Vec<LedWrite>),
}

struct Fake {
    zones: Vec<Zone>,
    hardware: bool,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Controller for Fake {
    fn name(&self) -> &str {
        "Fake"
    }
    fn zones(&self) -> &[Zone] {
        &self.zones
    }
    fn supported_modes(&self) -> &'static [Mode] {
        &Mode::ALL
    }
    fn hardware_animates(&self, _mode: Mode) -> bool {
        self.hardware
    }
    fn set_correction(&mut self, _correction: Correction) {}
    fn set_mode(&mut self, mode: Mode, speed: u8) -> Result<()> {
        self.calls.lock().unwrap().push(Call::Mode(mode, speed));
        Ok(())
    }
    fn write_zones(&mut self, zones: &[ZoneWrite]) -> Result<()> {
        self.calls.lock().unwrap().push(Call::Zones(zones.to_vec()));
        Ok(())
    }
    fn write_leds(&mut self, zones: &[ZoneWrite], leds: &[LedWrite]) -> Result<()> {
        self.calls.lock().unwrap().push(Call::Leds(zones.to_vec(), leds.to_vec()));
        Ok(())
    }
}

fn multi_zone(hardware: bool) -> (Box<dyn Controller>, Arc<Mutex<Vec<Call>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        zones: vec![Zone::all(0, "All Zones"), Zone::new(1, "Logo"), Zone::new(2, "Accent")],
        hardware,
        calls: Arc::clone(&calls),
    };
    (Box::new(fake), calls)
}

fn card(device: usize, zone: u8, enabled: bool, color: Rgb) -> Card {
    Card { device, zone, enabled, color, end: color }
}

#[test]
fn unchecked_zone_is_off_even_when_all_zones_is_checked() {
    let controllers = vec![multi_zone(true).0];
    let plans = engine::resolve(
        &[card(0, 0, true, ORANGE), card(0, 1, true, ORANGE), card(0, 2, false, [0, 0, 0])],
        &DeviceInfo::all(&controllers),
    );
    assert_eq!(
        plans,
        [DevicePlan::new(0, vec![ZoneWrite::lit(0, ORANGE), ZoneWrite::lit(1, ORANGE), ZoneWrite::off(2)])]
    );
}

#[test]
fn all_zones_is_written_before_the_zones_it_covers() {
    let controllers = vec![multi_zone(true).0];
    let plans = engine::resolve(
        &[card(0, 1, true, BLUE), card(0, 2, false, ORANGE), card(0, 0, true, ORANGE)],
        &DeviceInfo::all(&controllers),
    );
    let order: Vec<u8> = plans[0].zones.iter().map(|zw| zw.zone).collect();
    assert_eq!(order, [0, 1, 2]);
}

#[test]
fn unchecked_all_zones_turns_the_rest_of_the_device_off() {
    let controllers = vec![multi_zone(true).0];
    let plans = engine::resolve(
        &[card(0, 0, false, ORANGE), card(0, 1, true, BLUE), card(0, 2, false, ORANGE)],
        &DeviceInfo::all(&controllers),
    );
    assert_eq!(plans[0].zones, [ZoneWrite::off(0), ZoneWrite::lit(1, BLUE), ZoneWrite::off(2)]);
}

#[test]
fn device_with_nothing_checked_is_left_alone() {
    let controllers = vec![multi_zone(true).0, multi_zone(true).0];
    let plans = engine::resolve(
        &[card(0, 0, false, ORANGE), card(0, 1, false, ORANGE), card(1, 0, true, ORANGE)],
        &DeviceInfo::all(&controllers),
    );
    assert_eq!(plans, [DevicePlan::new(1, vec![ZoneWrite::lit(0, ORANGE)])]);
}

#[test]
fn zone_zero_is_a_real_zone_when_not_flagged_all() {
    // ASRock numbers its physical zones from 0 and has no all-zones card
    let fake = Fake {
        zones: vec![Zone::new(0, "RGB Header 1"), Zone::new(1, "PCH")],
        hardware: true,
        calls: Arc::default(),
    };
    let controllers: Vec<Box<dyn Controller>> = vec![Box::new(fake)];
    let plans = engine::resolve(&[card(0, 1, true, BLUE), card(0, 0, false, ORANGE)], &DeviceInfo::all(&controllers));
    assert_eq!(plans[0].zones, [ZoneWrite::lit(1, BLUE), ZoneWrite::off(0)]);
}

#[test]
fn apply_sets_the_mode_once_then_writes_the_zones() {
    let (ctrl, calls) = multi_zone(true);
    let mut controllers = vec![ctrl];
    let zones = vec![ZoneWrite::lit(0, ORANGE), ZoneWrite::off(2)];
    let plans = [DevicePlan::new(0, zones.clone())];

    let failures = engine::apply(&mut controllers, Mode::ColorCycle, 2.7, &plans);

    assert!(failures.is_empty());
    assert_eq!(*calls.lock().unwrap(), [Call::Mode(Mode::ColorCycle, 2), Call::Zones(zones)]);
}

#[test]
fn turn_off_blacks_out_every_zone_in_off_mode() {
    let (ctrl, calls) = multi_zone(true);
    let mut controllers = vec![ctrl];
    engine::turn_off(&mut controllers);
    let black = |zone| ZoneWrite::lit(zone, [0, 0, 0]);
    assert_eq!(
        *calls.lock().unwrap(),
        [Call::Mode(Mode::Off, 1), Call::Zones(vec![black(0), black(1), black(2)])]
    );
}

#[test]
fn only_devices_without_the_effect_in_hardware_need_the_software_loop() {
    let controllers = vec![multi_zone(true).0, multi_zone(false).0];
    let plans = [
        DevicePlan::new(0, vec![ZoneWrite::lit(0, ORANGE)]),
        DevicePlan::new(1, vec![ZoneWrite::lit(0, ORANGE)]),
    ];
    let software = engine::software_plans(&controllers, Mode::Breathing, &plans);
    assert_eq!(software.iter().map(|p| p.device).collect::<Vec<_>>(), [1]);
    assert!(engine::software_plans(&controllers, Mode::Static, &plans).is_empty());
}

#[test]
fn software_frames_match_the_python_engine() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/software_frames.json");
    let rows: Vec<(String, f64, Rgb, Rgb)> =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert!(rows.len() > 1000);
    for (effect, t, base, expected) in rows {
        let mode = Mode::from_effect(&effect).unwrap();
        assert_eq!(engine::frame_color(mode, t, base), expected, "{effect} at t={t} from {base:?}");
    }
}

#[test]
fn device_test_paints_the_all_zone_in_each_test_colour() {
    let (mut ctrl, calls) = multi_zone(true);
    let mut shown = Vec::new();
    engine::test_colors(ctrl.as_mut(), std::time::Duration::ZERO, |label| shown.push(label.to_string())).unwrap();

    assert_eq!(shown, ["Red", "Green", "Blue", "White"]);
    let expected: Vec<Call> = engine::TEST_COLORS
        .iter()
        .flat_map(|&(_, shade)| [Call::Mode(Mode::Static, 1), Call::Zones(vec![ZoneWrite::lit(0, shade)])])
        .collect();
    assert_eq!(*calls.lock().unwrap(), expected);
}

#[test]
fn device_test_paints_every_zone_of_a_device_without_an_all_zone() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut fake = Fake {
        zones: vec![Zone::new(0, "Left"), Zone::new(1, "Right")],
        hardware: true,
        calls: Arc::clone(&calls),
    };
    engine::test_colors(&mut fake, std::time::Duration::ZERO, |_| {}).unwrap();
    let first = calls.lock().unwrap()[1].clone();
    assert_eq!(first, Call::Zones(vec![ZoneWrite::lit(0, [255, 0, 0]), ZoneWrite::lit(1, [255, 0, 0])]));
}

const BLACK: Rgb = [0, 0, 0];
const WHITE: Rgb = [255, 255, 255];

fn rings(leds: &[u16]) -> Vec<Ring> {
    leds.iter().map(|&n| Ring::new(n)).collect()
}

#[test]
fn a_gradient_run_fades_to_its_end_colour_in_the_middle_and_back() {
    assert_eq!(engine::gradient(BLACK, WHITE, &rings(&[4]), 100), [BLACK, [128; 3], WHITE, [128; 3]]);
}

#[test]
fn a_gradient_repeats_per_fan_and_stops_at_the_zone_capacity() {
    let leds = engine::gradient(BLACK, WHITE, &rings(&[2, 2, 2]), 5);
    assert_eq!(leds, [BLACK, WHITE, BLACK, WHITE, BLACK]);
}

#[test]
fn a_ring_gradient_can_start_at_any_led() {
    // Starting at the last of 8 LEDs puts the end colour on the 4th
    let leds = engine::gradient(BLACK, WHITE, &[Ring { leds: 8, start: 7 }], 100);
    assert_eq!(leds[7], BLACK);
    assert_eq!(leds[3], WHITE);
    assert_eq!(leds[0], leds[6], "symmetric around the start LED");
    assert_eq!(leds[2], leds[4]);
}

#[test]
fn a_strip_gradient_runs_once_from_the_first_led_to_the_last() {
    let leds = engine::strip_gradient(BLACK, WHITE, 8);
    assert_eq!(leds.len(), 8);
    assert_eq!((leds[0], leds[7]), (BLACK, WHITE));
    assert!(leds.windows(2).all(|pair| pair[0][0] < pair[1][0]), "{leds:?}");
    assert_eq!(engine::strip_gradient(BLACK, WHITE, 1), [BLACK]);
}

#[test]
fn a_gradient_without_a_layout_spans_a_short_zone_whole() {
    assert_eq!(engine::gradient(BLACK, WHITE, &[], 4), [BLACK, [128; 3], WHITE, [128; 3]]);
}

#[test]
fn a_gradient_without_a_layout_spans_the_default_run() {
    let leds = engine::gradient(BLACK, WHITE, &[], 1000);
    assert_eq!(leds.len(), usize::from(engine::DEFAULT_RUN));
    assert_eq!(leds[usize::from(engine::DEFAULT_RUN) / 2], WHITE);
}

/// A board with an all-zones card, a one-colour header and a 60-LED one.
fn per_led_board() -> (Box<dyn Controller>, Arc<Mutex<Vec<Call>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let fake = Fake {
        zones: vec![Zone::all(0, "All Zones"), Zone::new(1, "JRGB"), Zone::new(2, "JRAINBOW").addressable(60)],
        hardware: true,
        calls: Arc::clone(&calls),
    };
    (Box::new(fake), calls)
}

#[test]
fn gradients_move_lit_per_led_zones_out_of_the_uniform_writes() {
    let (ctrl, _) = per_led_board();
    let controllers = vec![ctrl];
    let devices = DeviceInfo::all(&controllers);
    let mut cards = [card(0, 0, false, BLACK), card(0, 1, true, ORANGE), card(0, 2, true, BLACK)];
    cards[2].end = WHITE;
    let mut plans = engine::resolve(&cards, &devices);

    engine::gradients(&mut plans, &cards, &devices, |device, zone| {
        assert_eq!((device, zone), (0, 2));
        rings(&[4, 4])
    });

    assert_eq!(plans[0].zones, [ZoneWrite::off(0), ZoneWrite::lit(1, ORANGE)]);
    assert_eq!(plans[0].leds, [LedWrite { zone: 2, leds: engine::gradient(BLACK, WHITE, &rings(&[4, 4]), 60) }]);
}

#[test]
fn a_strip_takes_its_gradient_end_to_end_whatever_the_layout() {
    let stick = Fake {
        zones: vec![Zone::all(0, "All LEDs").addressable(8).strip()],
        hardware: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let controllers: Vec<Box<dyn Controller>> = vec![Box::new(stick)];
    let devices = DeviceInfo::all(&controllers);
    let mut cards = [card(0, 0, true, BLACK)];
    cards[0].end = WHITE;
    let mut plans = engine::resolve(&cards, &devices);

    engine::gradients(&mut plans, &cards, &devices, |_, _| rings(&[16]));

    assert!(plans[0].zones.is_empty());
    assert_eq!(plans[0].leds, [LedWrite { zone: 0, leds: engine::strip_gradient(BLACK, WHITE, 8) }]);
}

#[test]
fn a_one_colour_card_shows_the_middle_of_its_gradient() {
    let gpu = Fake {
        zones: vec![Zone::new(0, "GPU").blend()],
        hardware: true,
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let controllers: Vec<Box<dyn Controller>> = vec![Box::new(gpu)];
    let devices = DeviceInfo::all(&controllers);
    let mut cards = [card(0, 0, true, [0, 0, 255])];
    cards[0].end = [255, 0, 100];
    let mut plans = engine::resolve(&cards, &devices);

    engine::gradients(&mut plans, &cards, &devices, |_, _| Vec::new());

    assert_eq!(plans[0].zones, [ZoneWrite::lit(0, [128, 0, 178])]);
    assert!(plans[0].leds.is_empty());

    cards[0].enabled = false;
    let mut plans = engine::resolve(&cards, &devices);
    engine::gradients(&mut plans, &cards, &devices, |_, _| Vec::new());
    assert!(plans.is_empty());
}

#[test]
fn a_dark_per_led_zone_stays_a_dark_uniform_write() {
    let (ctrl, _) = per_led_board();
    let controllers = vec![ctrl];
    let devices = DeviceInfo::all(&controllers);
    let cards = [card(0, 1, true, ORANGE), card(0, 2, false, BLACK)];
    let mut plans = engine::resolve(&cards, &devices);
    engine::gradients(&mut plans, &cards, &devices, |_, _| Vec::new());
    assert_eq!(plans[0].zones, [ZoneWrite::lit(1, ORANGE), ZoneWrite::off(2)]);
    assert!(plans[0].leds.is_empty());
}

#[test]
fn gradient_apply_writes_leds_or_falls_back_to_static() {
    let (board, board_calls) = per_led_board();
    let (plain, plain_calls) = multi_zone(true);
    let mut controllers = vec![board, plain];
    let leds = vec![LedWrite { zone: 2, leds: vec![ORANGE; 3] }];
    let plans = [
        DevicePlan { device: 0, zones: vec![ZoneWrite::lit(1, BLUE)], leds: leds.clone() },
        DevicePlan::new(1, vec![ZoneWrite::lit(1, BLUE)]),
    ];

    let failures = engine::apply(&mut controllers, Mode::Gradient, 1.0, &plans);

    assert!(failures.is_empty());
    assert_eq!(*board_calls.lock().unwrap(), [Call::Leds(vec![ZoneWrite::lit(1, BLUE)], leds)]);
    assert_eq!(
        *plain_calls.lock().unwrap(),
        [Call::Mode(Mode::Static, 1), Call::Zones(vec![ZoneWrite::lit(1, BLUE)])]
    );
}

mod worker {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use frugalrgb_core::worker::{Command, Event, Worker};

    fn plan(zones: Vec<ZoneWrite>) -> Vec<DevicePlan> {
        vec![DevicePlan::new(0, zones)]
    }

    #[test]
    fn applies_reports_and_switches_off_on_shutdown() {
        let (ctrl, calls) = multi_zone(true);
        let (events, inbox) = mpsc::channel();
        let worker = Worker::spawn(vec![ctrl], move |e| events.send(e).unwrap());

        let zones = vec![ZoneWrite::lit(0, ORANGE), ZoneWrite::off(2)];
        worker.send(Command::Apply { mode: Mode::Static, speed: 1.0, plans: plan(zones.clone()) });
        assert_eq!(inbox.recv_timeout(Duration::from_secs(5)).unwrap(), Event::Applied { failures: vec![] });

        worker.shutdown(true);
        let black = |zone| ZoneWrite::lit(zone, [0, 0, 0]);
        assert_eq!(
            *calls.lock().unwrap(),
            [
                Call::Mode(Mode::Static, 1),
                Call::Zones(zones),
                Call::Mode(Mode::Off, 1),
                Call::Zones(vec![black(0), black(1), black(2)]),
            ]
        );
    }

    #[test]
    fn streams_frames_to_devices_without_the_effect_in_hardware() {
        let (ctrl, calls) = multi_zone(false);
        let (events, inbox) = mpsc::channel();
        let worker = Worker::spawn(vec![ctrl], move |e| events.send(e).unwrap());

        let zones = vec![ZoneWrite::lit(1, ORANGE), ZoneWrite::off(2)];
        worker.send(Command::Apply { mode: Mode::Strobe, speed: 1.0, plans: plan(zones) });
        inbox.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(250));
        worker.shutdown(false);

        let calls = calls.lock().unwrap();
        let frames: Vec<&Vec<ZoneWrite>> =
            calls.iter().skip(2).filter_map(|c| if let Call::Zones(z) = c { Some(z) } else { None }).collect();
        assert!(frames.len() >= 4, "expected a stream of frames, got {}", frames.len());
        // The dark zone stays dark in every frame; the lit one keeps its id
        assert!(frames.iter().all(|f| f[1] == ZoneWrite::off(2) && f[0].zone == 1 && f[0].color.is_some()));
        // No mode change between frames
        assert_eq!(calls.iter().filter(|c| matches!(c, Call::Mode(..))).count(), 1);
    }

    #[test]
    fn jobs_run_on_the_device_thread_with_the_devices() {
        let (ctrl, calls) = multi_zone(true);
        let worker = Worker::spawn(vec![ctrl], |_| {});
        let (names, inbox) = mpsc::channel();
        worker.send(Command::Run(Box::new(move |controllers| {
            controllers[0].set_mode(Mode::Rainbow, 2).unwrap();
            names.send(controllers[0].name().to_string()).unwrap();
        })));
        assert_eq!(inbox.recv_timeout(Duration::from_secs(5)).unwrap(), "Fake");
        worker.shutdown(false);
        assert_eq!(*calls.lock().unwrap(), [Call::Mode(Mode::Rainbow, 2)]);
    }

    #[test]
    fn hardware_effects_are_written_once() {
        let (ctrl, calls) = multi_zone(true);
        let (events, inbox) = mpsc::channel();
        let worker = Worker::spawn(vec![ctrl], move |e| events.send(e).unwrap());
        worker.send(Command::Apply {
            mode: Mode::Breathing,
            speed: 1.0,
            plans: plan(vec![ZoneWrite::lit(0, ORANGE)]),
        });
        inbox.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(120));
        worker.shutdown(false);
        assert_eq!(calls.lock().unwrap().len(), 2);
    }
}
