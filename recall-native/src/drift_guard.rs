//! Drift guard: decides when the picture is re-seeked to follow the sound clock, and to where.
//! Pure logic; `NativePreview::position` reads the clocks and sends the seek.
//!
//! Why: with sound, the sound runs the clock and the video player runs its own. Every 500 ms the
//! transport compared them and, past 75 ms apart, seeked the picture to the sound's time. A seek is
//! not free: Media Foundation decodes from the keyframe before the target (up to a GOP of full
//! resolution frames) before it shows anything, and the sound plays on meanwhile. So whenever one
//! seek cost more than 75 ms the picture landed that far behind again, and the next check seeked
//! again, forever. Past 500 ms per seek the next seek went out before the last one landed: the
//! player worked through a queue of seeks and showed one frame per landed seek, about 1 fps, while
//! the sound played on (a user report, 2026-12-06, after much seek dragging and replaying). A
//! pause and play did not escape it: that Play lands late too and starts the same loop.
//!
//! The guard waits for its own seek to land before it judges again, aims the next seek ahead by
//! what the last one cost (so the picture lands where the sound is by then), and leaves more time
//! between corrections that keep coming back.
use std::cell::Cell;
use std::time::{Duration, Instant};

/// How often the clocks are compared while both play.
pub const CHECK_EVERY: Duration = Duration::from_millis(500);
/// Picture and sound this close together count as in step.
pub const TOLERANCE: f64 = 0.075;
/// A drift seek not seen landing by then counts as landed (the player's position may not say).
const LANDING_TIMEOUT: Duration = Duration::from_secs(2);
/// The furthest ahead a seek is aimed: more than any seek should cost.
const MAX_LEAD: f64 = 1.5;
/// Corrections in a row before the gap between them stops growing (0.5, 1, 2, 4 s).
const MAX_BACKOFF_STEPS: u32 = 3;
/// Corrections in a row worth a line in the player log.
pub const STREAK_WORTH_LOGGING: u32 = 4;

/// One clock read while the sound plays.
#[derive(Clone, Copy, Debug)]
pub struct Read {
    /// The sound clock, seconds.
    pub sound: f64,
    /// The video player's own position, seconds.
    pub picture: f64,
    /// The video player reports Playing (a Paused one is the picture guard's, `picture_guard.rs`).
    pub picture_playing: bool,
    /// The sound clock moved lately (a frozen one is the stall check's, `audio_stalled`).
    pub sound_moving: bool,
}

#[derive(Clone, Copy)]
struct Sent {
    target: f64,
    at: Instant,
}

pub struct DriftGuard {
    last_check: Cell<Instant>,
    /// The drift seek on its way to the player.
    sent: Cell<Option<Sent>>,
    last_seek: Cell<Option<Instant>>,
    /// Corrections in a row that did not bring the picture into step.
    streak: Cell<u32>,
    /// What a seek costs on this clip, seconds: the next seek aims this far past the sound.
    lead: Cell<f64>,
}

impl Default for DriftGuard {
    fn default() -> Self {
        Self {
            last_check: Cell::new(Instant::now()),
            sent: Cell::new(None),
            last_seek: Cell::new(None),
            streak: Cell::new(0),
            lead: Cell::new(0.0),
        }
    }
}

impl DriftGuard {
    /// Play, pause or seek: the next check waits a full interval, and nothing is on its way. What a
    /// seek costs stays known (same clip, same player).
    pub fn reset(&self, now: Instant) {
        self.last_check.set(now);
        self.sent.set(None);
        self.last_seek.set(None);
        self.streak.set(0);
    }

    /// A new clip or player: forget what seeks cost too.
    pub fn forget(&self, now: Instant) {
        self.reset(now);
        self.lead.set(0.0);
    }

    /// Corrections in a row so far (player log).
    pub fn streak(&self) -> u32 {
        self.streak.get()
    }

    /// How far ahead the next correction aims, seconds (player log).
    pub fn lead(&self) -> f64 {
        self.lead.get()
    }

    /// A check is due: the caller reads the clocks only then.
    pub fn due(&self, now: Instant) -> bool {
        now.duration_since(self.last_check.get()) >= CHECK_EVERY
    }

    /// The picture time to seek to now, if any.
    pub fn check(&self, read: Read, now: Instant) -> Option<f64> {
        if !self.due(now) {
            return None;
        }
        self.last_check.set(now);
        if !read.picture_playing || !read.sound_moving {
            return None;
        }
        let behind = read.sound - read.picture;
        if let Some(sent) = self.sent.get() {
            // Our own seek has not played on from its target yet: judging now would only send
            // another seek behind it.
            let landed = read.picture > sent.target + 0.010;
            if !landed && now.duration_since(sent.at) < LANDING_TIMEOUT {
                return None;
            }
            self.sent.set(None);
            if landed {
                // Aimed `lead` ahead and still `behind`: the seek cost lead + behind.
                self.lead.set((self.lead.get() + behind).clamp(0.0, MAX_LEAD));
            }
        }
        // The gap a further correction must wait for: 0.5, 1, 2, then 4 s.
        let gap = CHECK_EVERY * 2u32.pow(self.streak.get().min(MAX_BACKOFF_STEPS));
        let recent = self.last_seek.get().is_some_and(|at| now.duration_since(at) < gap);
        if behind.abs() <= TOLERANCE {
            // In step right after a seek proves little: the streak ends once it held a full gap.
            if !recent {
                self.streak.set(0);
            }
            return None;
        }
        if recent {
            return None;
        }
        let target = read.sound + self.lead.get();
        self.sent.set(Some(Sent { target, at: now }));
        self.last_seek.set(Some(now));
        self.streak.set(self.streak.get() + 1);
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A Media Foundation player as the transport sees it: each seek takes `cost` seconds of decode
    /// before the picture moves again; seeks sent meanwhile queue behind it; while one is under way
    /// the player reports its target and the picture on screen does not change.
    struct Picture {
        shown: f64,
        cost: f64,
        busy: Option<(f64, f64)>,
        queue: VecDeque<f64>,
        landed: u32,
    }

    impl Picture {
        fn new(at: f64, cost: f64) -> Self {
            Self { shown: at, cost, busy: None, queue: VecDeque::new(), landed: 0 }
        }
        fn seek(&mut self, target: f64, t: f64) {
            if self.busy.is_none() { self.busy = Some((target, t + self.cost)) } else { self.queue.push_back(target) }
        }
        fn reported(&self) -> f64 {
            self.busy.map_or(self.shown, |(target, _)| target)
        }
        /// True when the picture on screen moved this step.
        fn step(&mut self, t: f64, dt: f64) -> bool {
            match self.busy {
                Some((target, lands)) if t >= lands => {
                    self.shown = target;
                    self.landed += 1;
                    self.busy = self.queue.pop_front().map(|next| (next, t + self.cost));
                    true
                }
                Some(_) => false,
                None => {
                    self.shown += dt;
                    true
                }
            }
        }
    }

    struct Outcome {
        seeks: u32,
        /// Share of the last 5 s the picture moved on screen.
        moving: f64,
        /// Sound minus picture at the end, seconds.
        apart: f64,
    }

    /// 15 s of playback at 60 reads a second. The picture starts `late` seconds behind the sound
    /// (its Play landed late, or it was played again by the picture guard).
    fn play(cost: f64, late: f64) -> Outcome {
        let t0 = Instant::now();
        let guard = DriftGuard::default();
        guard.reset(t0);
        let mut picture = Picture::new(100.0 - late, cost);
        let (dt, mut seeks, mut moved, mut counted) = (1.0 / 60.0, 0, 0, 0);
        for frame in 1..=900u32 {
            let t = f64::from(frame) * dt;
            let sound = 100.0 + t;
            let moving = picture.step(t, dt);
            if t > 10.0 {
                counted += 1;
                moved += u32::from(moving);
            }
            let read = Read { sound, picture: picture.reported(), picture_playing: true, sound_moving: true };
            if let Some(target) = guard.check(read, t0 + Duration::from_secs_f64(t)) {
                picture.seek(target, t);
                seeks += 1;
            }
        }
        let apart = 100.0 + 900.0 * dt - picture.reported();
        Outcome { seeks, moving: f64::from(moved) / f64::from(counted), apart }
    }

    /// The reported bug: a full-resolution clip whose seeks cost 600 ms. The picture started 400 ms
    /// late. Before the fix it re-seeked every 500 ms for as long as it played, each seek queued
    /// behind the last, and the picture moved once per landed seek.
    #[test]
    fn slow_seeks_do_not_lock_the_picture_into_one_frame_per_seek() {
        let out = play(0.6, 0.4);
        assert!(out.moving > 0.95, "the picture moved {:.0}% of the last 5 s", out.moving * 100.0);
        assert!(out.apart.abs() <= TOLERANCE, "picture {:.3} s behind the sound at the end", out.apart);
        assert!(out.seeks <= 4, "{} drift seeks in 15 s", out.seeks);
    }

    #[test]
    fn seeks_slower_than_the_tolerance_settle_too() {
        // 250 ms a seek: before the fix the picture lost a quarter second every 500 ms, for good.
        let out = play(0.25, 0.3);
        assert!(out.moving > 0.95, "the picture moved {:.0}% of the last 5 s", out.moving * 100.0);
        assert!(out.apart.abs() <= TOLERANCE, "picture {:.3} s behind the sound at the end", out.apart);
        assert!(out.seeks <= 4, "{} drift seeks in 15 s", out.seeks);
    }

    #[test]
    fn a_cheap_seek_corrects_once() {
        let out = play(0.02, 0.3);
        assert_eq!(out.seeks, 1);
        assert!(out.apart.abs() <= TOLERANCE);
    }

    #[test]
    fn pictures_in_step_are_left_alone() {
        let out = play(0.3, 0.05);
        assert_eq!(out.seeks, 0);
    }

    #[test]
    fn a_paused_picture_or_a_frozen_sound_is_not_seeked() {
        let t0 = Instant::now();
        let guard = DriftGuard::default();
        guard.reset(t0);
        let paused = Read { sound: 10.0, picture: 9.0, picture_playing: false, sound_moving: true };
        let frozen = Read { sound: 10.0, picture: 11.0, picture_playing: true, sound_moving: false };
        for step in 1..20u64 {
            let now = t0 + CHECK_EVERY * step as u32;
            assert_eq!(guard.check(paused, now), None);
            assert_eq!(guard.check(frozen, now + Duration::from_millis(1)), None);
        }
    }

    #[test]
    fn corrections_that_keep_coming_back_space_out() {
        // A picture that can never keep up (it plays slower than the sound): seeks land and fall
        // behind again. The gap between corrections grows to 4 s instead of a seek every 500 ms.
        let t0 = Instant::now();
        let guard = DriftGuard::default();
        guard.reset(t0);
        let mut seeks = Vec::new();
        let mut picture = 0.0;
        for step in 1..=600u32 {
            let t = f64::from(step) * 0.05;
            picture += 0.05 * 0.5;
            let read = Read { sound: t, picture, picture_playing: true, sound_moving: true };
            if let Some(target) = guard.check(read, t0 + Duration::from_secs_f64(t)) {
                picture = target;
                seeks.push(t);
            }
        }
        assert!(seeks.len() <= 10, "{} seeks in 30 s: {seeks:?}", seeks.len());
        let last_gap = seeks[seeks.len() - 1] - seeks[seeks.len() - 2];
        assert!(last_gap >= 3.9, "last gap {last_gap:.2} s");
    }

    #[test]
    fn reset_keeps_what_a_seek_costs_and_forget_drops_it() {
        let t0 = Instant::now();
        let guard = DriftGuard::default();
        guard.lead.set(0.4);
        guard.reset(t0);
        assert!((guard.lead() - 0.4).abs() < 1e-9);
        guard.forget(t0);
        assert_eq!(guard.lead(), 0.0);
    }
}
