//! Level-meter ballistics, shared by the Settings > Audio strips and the editor's export
//! meters: the bar rises smoothly to a louder level, falls slowly after it, and a peak-hold
//! line waits at each new peak and then falls. Pure maths on each frame's elapsed time, so a
//! meter moves the same at any refresh rate and asks for frames only while it still moves.
use std::time::Instant;

use crate::services::meters::FLOOR_DB;

/// Rise time constant: the bar covers about 63% of a jump in this time (smooth, no snap).
pub const ATTACK_S: f32 = 0.05;
/// How fast the bar falls once the level drops: the full 60 dB scale empties in 2 s.
pub const RELEASE_DB_PER_S: f32 = 30.0;
/// How long the peak-hold line stays at a new peak before it falls.
pub const HOLD_S: f32 = 1.0;
/// How fast the peak-hold line falls after its wait: as fast as the bar (never below it).
pub const HOLD_FALL_DB_PER_S: f32 = RELEASE_DB_PER_S;
/// The bottom of the drawn scale (`bar_fraction`): a silent meter below it is done moving.
const VISIBLE_FLOOR_DB: f32 = -60.0;
/// Longest frame step: a stalled or first frame never jumps the bar.
const MAX_DT_S: f32 = 0.1;
/// Within this many dB counts as arrived (the smooth rise only approaches its level).
const SETTLED_DB: f32 = 0.05;

/// One meter's displayed state, in dB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Meter {
    /// The bar.
    pub rms: f32,
    /// The peak-hold line.
    pub hold: f32,
    /// Seconds since the peak-hold line last rose.
    held_s: f32,
}

impl Default for Meter {
    fn default() -> Self {
        Self { rms: FLOOR_DB, hold: FLOOR_DB, held_s: 0.0 }
    }
}

impl Meter {
    /// Moves the meter `dt_s` seconds towards `level` (rms dB, peak dB; `None` = silent or
    /// off). Returns whether it still moves, so the caller keeps asking for frames.
    pub fn step(&mut self, level: Option<(f32, f32)>, dt_s: f32) -> bool {
        let dt = dt_s.clamp(0.0, MAX_DT_S);
        let (target, peak) = level.map_or((FLOOR_DB, FLOOR_DB), |(rms, peak)| (rms.max(FLOOR_DB), peak.max(FLOOR_DB)));
        if target > self.rms {
            self.rms += (target - self.rms) * (1.0 - (-dt / ATTACK_S).exp());
        } else {
            self.rms = (self.rms - RELEASE_DB_PER_S * dt).max(target);
        }
        if peak >= self.hold {
            self.hold = peak;
            self.held_s = 0.0;
        } else {
            self.held_s += dt;
            if self.held_s > HOLD_S {
                self.hold = (self.hold - HOLD_FALL_DB_PER_S * dt).max(self.rms).max(FLOOR_DB);
            }
        }
        // Silent and below the drawn scale: nothing left to see, so stop at the floor.
        if level.is_none() && self.rms < VISIBLE_FLOOR_DB && self.hold < VISIBLE_FLOOR_DB {
            *self = Self::default();
        }
        (self.rms - target).abs() > SETTLED_DB || self.hold > self.rms.max(peak) + SETTLED_DB
    }

    /// The meter shows anything (a bar or a peak-hold line above the floor).
    pub fn shows(&self) -> bool {
        self.rms > FLOOR_DB || self.hold > FLOOR_DB
    }
}

/// A row of meters stepped together once per drawn frame.
#[derive(Default)]
pub struct MeterBank {
    meters: Vec<Meter>,
    at: Option<Instant>,
    /// Some meter still moves: the page keeps asking for animation frames.
    pub moving: bool,
}

impl MeterBank {
    /// Steps every meter to its level at `now` and returns them (the count follows `levels`;
    /// a new count starts every meter at the floor).
    pub fn step(&mut self, levels: &[Option<(f32, f32)>], now: Instant) -> Vec<Meter> {
        let dt = self.at.map_or(0.0, |at| now.saturating_duration_since(at).as_secs_f32());
        self.at = Some(now);
        if self.meters.len() != levels.len() {
            self.meters = vec![Meter::default(); levels.len()];
        }
        let mut moving = false;
        for (meter, level) in self.meters.iter_mut().zip(levels) {
            moving |= meter.step(*level, dt);
        }
        self.moving = moving;
        self.meters.clone()
    }

    /// Meters already resting at `levels` (a screenshot run draws one frame, no motion).
    pub fn at_rest(levels: &[Option<(f32, f32)>]) -> Vec<Meter> {
        levels.iter().map(|level| level.map_or_else(Meter::default, |(rms, peak)| Meter { rms: rms.max(FLOOR_DB), hold: peak.max(rms).max(FLOOR_DB), held_s: 0.0 })).collect()
    }

    /// Forgets every meter (their panel left the screen): nothing moves, nothing asks for frames.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
#[path = "meter_ballistics_tests.rs"]
mod tests;
