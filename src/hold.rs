//! Held-key scroll repeat.
//!
//! Hyprland cancels key repeat on every axis event, so a key bound to
//! `wlptrctl scroll` would scroll once and stop. Instead, the press bind sends
//! a start, the release bind sends a stop, and the daemon repeats in between.
//!
//! This module is pure logic with no Wayland types, so it can be tested with
//! synthetic instants.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Hard limit on how long a hold can last, in case a release is lost (session
/// lock, VT switch, keyboard unplugged, ...).
pub const MAX_HOLD: Duration = Duration::from_secs(10);

/// How many recent directional stops to remember for stale-start detection.
const RECENT_STOPS: usize = 8;

#[derive(Debug, Clone, Copy)]
struct Active {
    vertical: i32,
    horizontal: i32,
    period: Duration,
    next_tick: Instant,
    deadline: Instant,
    stamp: u64,
}

/// Result of polling the hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    /// Nothing to do yet (or no hold active).
    Idle,
    /// Emit one scroll step.
    Step(i32, i32),
    /// The hold hit [`MAX_HOLD`] and was cleared.
    Expired,
}

#[derive(Debug, Default)]
pub struct ScrollHold {
    active: Option<Active>,
    /// Stamp of the newest wildcard (`0 0`) stop.
    last_wildcard_stop: u64,
    /// Newest stamp of recent directional stops.
    recent_stops: VecDeque<(i32, i32, u64)>,
}

impl ScrollHold {
    /// Whether a stop with this stamp has already been seen for this direction,
    /// meaning the start belongs to a tap whose release overtook the press.
    fn stopped_after(&self, vertical: i32, horizontal: i32, stamp: u64) -> bool {
        stamp < self.last_wildcard_stop
            || self
                .recent_stops
                .iter()
                .any(|&(v, h, s)| v == vertical && h == horizontal && stamp < s)
    }

    /// Starts a hold. The caller always emits one step straight away; the
    /// return value says whether repeating was armed.
    pub fn start(
        &mut self,
        now: Instant,
        vertical: i32,
        horizontal: i32,
        rate: u32,
        delay: Duration,
        stamp: u64,
    ) -> bool {
        if self.stopped_after(vertical, horizontal, stamp) {
            // Tap: the release has already arrived.
            return false;
        }
        if let Some(active) = &self.active {
            if stamp < active.stamp {
                // An older press arriving late; keep the newer hold.
                return false;
            }
        }
        if rate == 0 {
            // Key repeat disabled: tap only, but it still replaces any hold.
            self.active = None;
            return false;
        }
        let period = Duration::from_secs(1) / rate;
        self.active = Some(Active {
            vertical,
            horizontal,
            period,
            // The caller emits the first step now, so the first repeat waits
            // at least one period even with no delay.
            next_tick: now + delay.max(period),
            deadline: now + MAX_HOLD,
            stamp,
        });
        true
    }

    /// Handles a stop. `0 0` matches any hold. Returns whether a hold ended.
    pub fn stop(&mut self, vertical: i32, horizontal: i32, stamp: u64) -> bool {
        let wildcard = vertical == 0 && horizontal == 0;
        if wildcard {
            self.last_wildcard_stop = self.last_wildcard_stop.max(stamp);
        } else {
            if let Some(entry) = self
                .recent_stops
                .iter_mut()
                .find(|(v, h, _)| *v == vertical && *h == horizontal)
            {
                entry.2 = entry.2.max(stamp);
            } else {
                if self.recent_stops.len() == RECENT_STOPS {
                    self.recent_stops.pop_front();
                }
                self.recent_stops.push_back((vertical, horizontal, stamp));
            }
        }
        match &self.active {
            Some(active)
                if (wildcard
                    || (active.vertical == vertical && active.horizontal == horizontal))
                    && stamp >= active.stamp =>
            {
                self.active = None;
                true
            }
            _ => false,
        }
    }

    pub fn cancel(&mut self) {
        self.active = None;
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// When the daemon next needs to wake for this hold.
    pub fn next_wake(&self) -> Option<Instant> {
        self.active.map(|a| a.next_tick.min(a.deadline))
    }

    /// Yields at most one step per call. If the caller fell behind, the next
    /// tick is resynchronised to `now + period` rather than bursting.
    pub fn due(&mut self, now: Instant) -> Due {
        let Some(active) = &mut self.active else {
            return Due::Idle;
        };
        if now >= active.deadline {
            self.active = None;
            return Due::Expired;
        }
        if now < active.next_tick {
            return Due::Idle;
        }
        active.next_tick += active.period;
        if active.next_tick <= now {
            active.next_tick = now + active.period;
        }
        Due::Step(active.vertical, active.horizontal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELAY: Duration = Duration::from_millis(250);
    const RATE: u32 = 40; // 25 ms period

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn first_repeat_after_delay_then_every_period() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        assert!(hold.start(t0, 1, 0, RATE, DELAY, 10));
        assert_eq!(hold.due(t0), Due::Idle);
        assert_eq!(hold.due(t0 + ms(249)), Due::Idle);
        assert_eq!(hold.due(t0 + ms(250)), Due::Step(1, 0));
        assert_eq!(hold.due(t0 + ms(251)), Due::Idle);
        assert_eq!(hold.due(t0 + ms(274)), Due::Idle);
        assert_eq!(hold.due(t0 + ms(275)), Due::Step(1, 0));
        assert_eq!(hold.due(t0 + ms(300)), Due::Step(1, 0));
    }

    #[test]
    fn matching_stop_clears() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        assert!(hold.stop(1, 0, 20));
        assert!(!hold.is_active());
        assert_eq!(hold.due(t0 + ms(300)), Due::Idle);
    }

    #[test]
    fn mismatched_stop_does_not_clear() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        assert!(!hold.stop(-1, 0, 20));
        assert!(hold.is_active());
    }

    #[test]
    fn wildcard_stop_clears() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 0, -1, RATE, DELAY, 10);
        assert!(hold.stop(0, 0, 20));
        assert!(!hold.is_active());
    }

    #[test]
    fn stale_start_is_tap_only() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        // Release overtook the press.
        assert!(!hold.stop(1, 0, 20));
        assert!(!hold.start(t0, 1, 0, RATE, DELAY, 10));
        assert!(!hold.is_active());
        // Same after a wildcard stop.
        hold.stop(0, 0, 40);
        assert!(!hold.start(t0, -1, 0, RATE, DELAY, 30));
        assert!(!hold.is_active());
    }

    #[test]
    fn stop_for_other_direction_does_not_make_start_stale() {
        // Hold D, press U, release D: U's start may arrive after D's stop.
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        hold.stop(1, 0, 30);
        assert!(hold.start(t0, -1, 0, RATE, DELAY, 20));
        assert!(hold.is_active());
    }

    #[test]
    fn stop_older_than_active_start_is_ignored() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 20);
        assert!(!hold.stop(1, 0, 10));
        assert!(hold.is_active());
    }

    #[test]
    fn older_start_after_newer_keeps_newer() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        assert!(hold.start(t0, -1, 0, RATE, DELAY, 20));
        assert!(!hold.start(t0, 1, 0, RATE, DELAY, 10));
        assert_eq!(hold.due(t0 + DELAY), Due::Step(-1, 0));
    }

    #[test]
    fn newer_start_replaces_current() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        assert!(hold.start(t0, 0, 1, RATE, DELAY, 20));
        assert_eq!(hold.due(t0 + DELAY), Due::Step(0, 1));
    }

    #[test]
    fn watchdog_clears_at_max_hold() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        assert_eq!(hold.due(t0 + MAX_HOLD - ms(1)), Due::Step(1, 0));
        assert_eq!(hold.due(t0 + MAX_HOLD), Due::Expired);
        assert!(!hold.is_active());
        assert_eq!(hold.due(t0 + MAX_HOLD + ms(1)), Due::Idle);
    }

    #[test]
    fn no_burst_after_stall() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        let late = t0 + ms(1000);
        assert_eq!(hold.due(late), Due::Step(1, 0));
        assert_eq!(hold.due(late), Due::Idle);
        assert_eq!(hold.next_wake(), Some(late + ms(25)));
    }

    #[test]
    fn rate_zero_is_tap_only() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        assert!(!hold.start(t0, -1, 0, 0, DELAY, 20));
        assert!(!hold.is_active());
    }

    #[test]
    fn cancel_clears() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        hold.cancel();
        assert!(!hold.is_active());
        assert_eq!(hold.next_wake(), None);
    }

    #[test]
    fn next_wake_is_earlier_of_tick_and_deadline() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        assert_eq!(hold.next_wake(), None);
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        assert_eq!(hold.next_wake(), Some(t0 + DELAY));

        let mut long = ScrollHold::default();
        long.start(t0, 1, 0, RATE, MAX_HOLD + ms(5), 10);
        assert_eq!(long.next_wake(), Some(t0 + MAX_HOLD));
    }

    #[test]
    fn zero_delay_waits_one_period() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, Duration::ZERO, 10);
        assert_eq!(hold.due(t0), Due::Idle);
        assert_eq!(hold.due(t0 + ms(25)), Due::Step(1, 0));
    }

    #[test]
    fn stop_with_equal_stamp_counts() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 10);
        assert!(hold.stop(1, 0, 10));
        assert!(!hold.is_active());
    }

    #[test]
    fn wildcard_stop_older_than_active_start_is_ignored() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 20);
        assert!(!hold.stop(0, 0, 10));
        assert!(hold.is_active());
    }

    #[test]
    fn stale_start_leaves_other_direction_hold_alone() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.stop(-1, 0, 30);
        assert!(hold.start(t0, 1, 0, RATE, DELAY, 40));
        // A tap on U whose release overtook its press.
        assert!(!hold.start(t0, -1, 0, RATE, DELAY, 20));
        assert_eq!(hold.due(t0 + DELAY), Due::Step(1, 0));
    }

    #[test]
    fn recent_stops_keep_newest_stamp() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.stop(1, 0, 30);
        // An older stop for the same direction arriving late.
        hold.stop(1, 0, 10);
        assert!(!hold.start(t0, 1, 0, RATE, DELAY, 20));
        assert!(!hold.is_active());
    }

    #[test]
    fn recent_stops_evict_oldest_direction_at_ninth() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        for v in 1..=RECENT_STOPS as i32 + 1 {
            hold.stop(v, 0, 100);
        }
        // Direction 1 was evicted, so its earlier start now repeats.
        assert!(hold.start(t0, 1, 0, RATE, DELAY, 50));
        // Direction 2 is still remembered.
        assert!(!hold.start(t0, 2, 0, RATE, DELAY, 60));
        assert_eq!(hold.due(t0 + DELAY), Due::Step(1, 0));
    }

    #[test]
    fn older_rate_zero_start_keeps_active_hold() {
        let t0 = Instant::now();
        let mut hold = ScrollHold::default();
        hold.start(t0, 1, 0, RATE, DELAY, 20);
        assert!(!hold.start(t0, -1, 0, 0, DELAY, 10));
        assert!(hold.is_active());
    }
}
