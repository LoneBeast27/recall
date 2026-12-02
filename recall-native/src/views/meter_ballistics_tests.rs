use std::time::{Duration, Instant};

use super::*;

/// Steps `meter` for `seconds` at 60 frames a second, always towards `level`.
fn run(meter: &mut Meter, level: Option<(f32, f32)>, seconds: f32) -> bool {
    let frames = (seconds * 60.0).round() as usize;
    let mut moving = false;
    for _ in 0..frames {
        moving = meter.step(level, 1.0 / 60.0);
    }
    moving
}

#[test]
fn the_bar_rises_smoothly_not_in_one_frame() {
    let mut meter = Meter::default();
    meter.step(Some((-10.0, -7.0)), 1.0 / 60.0);
    assert!(meter.rms > FLOOR_DB && meter.rms < -50.0, "one frame covers about a third of the jump: {}", meter.rms);
    // One time constant covers about 63% of the 80 dB jump.
    let mut meter = Meter::default();
    run(&mut meter, Some((-10.0, -7.0)), ATTACK_S);
    let covered = (meter.rms - FLOOR_DB) / 80.0;
    assert!((covered - 0.63).abs() < 0.05, "covered {covered}");
    // Five time constants: there.
    run(&mut meter, Some((-10.0, -7.0)), 4.0 * ATTACK_S);
    assert!((meter.rms + 10.0).abs() < 0.6, "{}", meter.rms);
}

#[test]
fn the_rise_does_not_depend_on_the_refresh_rate() {
    let (mut at_60, mut at_240) = (Meter::default(), Meter::default());
    for _ in 0..6 {
        at_60.step(Some((-12.0, -9.0)), 1.0 / 60.0);
    }
    for _ in 0..24 {
        at_240.step(Some((-12.0, -9.0)), 1.0 / 240.0);
    }
    assert!((at_60.rms - at_240.rms).abs() < 0.01, "{} vs {}", at_60.rms, at_240.rms);
}

#[test]
fn the_bar_falls_at_the_release_rate() {
    let mut meter = Meter { rms: -10.0, hold: -10.0, held_s: 0.0 };
    run(&mut meter, Some((-50.0, -50.0)), 1.0);
    assert!((meter.rms - (-10.0 - RELEASE_DB_PER_S)).abs() < 0.01, "{}", meter.rms);
    // It stops at the level, not below it.
    run(&mut meter, Some((-50.0, -50.0)), 3.0);
    assert_eq!(meter.rms, -50.0);
}

#[test]
fn the_peak_line_waits_then_falls_and_never_below_the_bar() {
    let mut meter = Meter::default();
    meter.step(Some((-20.0, -3.0)), 1.0 / 60.0);
    assert_eq!(meter.hold, -3.0, "a new peak shows at once");
    // Quieter now: the line waits out the hold time where it is.
    run(&mut meter, Some((-20.0, -20.0)), HOLD_S - 0.05);
    assert_eq!(meter.hold, -3.0);
    // Then falls at its own rate.
    run(&mut meter, Some((-20.0, -20.0)), 0.55);
    let fallen = -3.0 - meter.hold;
    assert!((fallen - HOLD_FALL_DB_PER_S * 0.5).abs() < 0.6, "fell {fallen} dB");
    // And stops on the bar.
    run(&mut meter, Some((-20.0, -20.0)), 3.0);
    assert!((meter.hold - meter.rms).abs() < 0.01 && (meter.rms + 20.0).abs() < 0.1, "{meter:?}");
}

#[test]
fn a_louder_peak_restarts_the_wait() {
    let mut meter = Meter::default();
    meter.step(Some((-20.0, -12.0)), 1.0 / 60.0);
    run(&mut meter, Some((-20.0, -20.0)), 0.8);
    meter.step(Some((-20.0, -6.0)), 1.0 / 60.0);
    run(&mut meter, Some((-20.0, -20.0)), 0.8);
    assert_eq!(meter.hold, -6.0, "the wait counts from the newer peak");
}

#[test]
fn moving_stops_once_settled_so_frames_stop() {
    let mut meter = Meter::default();
    assert!(run(&mut meter, Some((-18.0, -15.0)), 0.1), "rising");
    assert!(!run(&mut meter, Some((-18.0, -15.0)), 1.0), "settled on a steady level");
    // Silence: bar and line fall, and once below the drawn scale the meter rests at the floor.
    assert!(run(&mut meter, None, 0.5));
    assert!(!run(&mut meter, None, 6.0));
    assert_eq!(meter, Meter::default());
    assert!(!meter.shows());
}

#[test]
fn a_stalled_frame_moves_no_more_than_a_short_one() {
    let mut stalled = Meter { rms: -10.0, hold: -10.0, held_s: 2.0 };
    stalled.step(Some((-60.0, -60.0)), 5.0);
    assert!((stalled.rms - (-10.0 - RELEASE_DB_PER_S * 0.1)).abs() < 0.01, "{}", stalled.rms);
}

#[test]
fn the_bank_resizes_and_reports_moving() {
    let start = Instant::now();
    let mut bank = MeterBank::default();
    let shown = bank.step(&[Some((-10.0, -8.0)), None], start);
    assert_eq!(shown.len(), 2);
    assert!(shown.iter().all(|m| *m == Meter::default() || m.hold == -8.0), "first frame: no elapsed time, peak at once");
    let shown = bank.step(&[Some((-10.0, -8.0)), None], start + Duration::from_millis(16));
    assert!(shown[0].rms > FLOOR_DB && bank.moving);
    assert_eq!(shown[1], Meter::default(), "a silent meter stays at the floor");
    assert_eq!(bank.step(&[None], start + Duration::from_millis(32)).len(), 1, "a new count starts over");
    bank.clear();
    assert!(!bank.moving);
}

#[test]
fn a_screenshot_draws_meters_at_rest() {
    let shown = MeterBank::at_rest(&[Some((-12.0, -9.0)), None]);
    assert_eq!((shown[0].rms, shown[0].hold), (-12.0, -9.0));
    assert_eq!(shown[1], Meter::default());
}

#[test]
fn a_full_bar_empties_in_two_seconds_and_the_peak_line_falls_as_fast() {
    // Full scale is -60..0 dB (`bar_fraction`).
    let mut meter = Meter { rms: 0.0, hold: 0.0, held_s: 0.0 };
    run(&mut meter, None, 1.0);
    assert!((meter.rms + 30.0).abs() < 0.01, "half way after 1 s: {}", meter.rms);
    let mut meter = Meter { rms: 0.0, hold: 0.0, held_s: 0.0 };
    run(&mut meter, None, 2.0 - 1.0 / 60.0);
    assert!(meter.rms > -60.0 && meter.rms < -59.0, "{}", meter.rms);
    run(&mut meter, None, 1.0 / 60.0);
    assert!(crate::services::meters::bar_fraction(meter.rms) < 1e-4, "empty at 2 s: {}", meter.rms);
    assert_eq!(HOLD_FALL_DB_PER_S, RELEASE_DB_PER_S);
}
