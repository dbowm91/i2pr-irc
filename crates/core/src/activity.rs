//! Optional upstream activity windows, independent of downstream attachment.
use crate::{NetworkId, WallTime};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const ACTIVITY_WEEK_SECONDS: u32 = 7 * 24 * 60 * 60;
pub const MAX_ACTIVITY_WINDOWS: usize = 32;
pub const MAX_ACTIVITY_JITTER_SECONDS: u32 = 6 * 60 * 60;
const UNIX_EPOCH_WEEK_OFFSET: i64 = 3 * 24 * 60 * 60;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum ActivityScheduleError {
    #[error("invalid weekly activity window")]
    InvalidWindow,
    #[error("activity window count must be between 1 and 32")]
    WindowCount,
    #[error("overlapping weekly activity windows")]
    Overlap,
    #[error("activity wall time outside supported range")]
    InvalidTime,
}

/// A half-open UTC interval, starting at a second since Monday 00:00.
/// Duration may cross midnight or the end of the week.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActivityWindow {
    start: u32,
    duration: u32,
    start_jitter: u32,
    end_jitter: u32,
}

impl ActivityWindow {
    pub fn new(
        start: u32,
        duration: u32,
        start_jitter: u32,
        end_jitter: u32,
    ) -> Result<Self, ActivityScheduleError> {
        if start >= ACTIVITY_WEEK_SECONDS
            || duration == 0
            || duration > ACTIVITY_WEEK_SECONDS
            || start_jitter > MAX_ACTIVITY_JITTER_SECONDS
            || end_jitter > MAX_ACTIVITY_JITTER_SECONDS
            || u64::from(start_jitter) + u64::from(end_jitter) >= u64::from(duration)
        {
            return Err(ActivityScheduleError::InvalidWindow);
        }
        Ok(Self {
            start,
            duration,
            start_jitter,
            end_jitter,
        })
    }

    pub fn start(self) -> u32 {
        self.start
    }

    pub fn duration(self) -> u32 {
        self.duration
    }

    pub fn start_jitter(self) -> u32 {
        self.start_jitter
    }

    pub fn end_jitter(self) -> u32 {
        self.end_jitter
    }
}

/// An enabled schedule. Absence of a schedule means always-on.
/// Keep the seed stable across restarts and independent for each Network.
#[derive(Clone, Eq, PartialEq)]
pub struct ActivitySchedule {
    seed: [u8; 32],
    windows: Vec<ActivityWindow>,
}

impl std::fmt::Debug for ActivitySchedule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActivitySchedule")
            .field("windows", &self.windows)
            .finish_non_exhaustive()
    }
}

/// The current intent and earliest subsequent effective window boundary.
/// Adjacent intervals can share a boundary without changing intent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActivityDecision {
    pub active: bool,
    pub next_boundary: Option<WallTime>,
}

impl ActivitySchedule {
    pub fn new(
        seed: [u8; 32],
        mut windows: Vec<ActivityWindow>,
    ) -> Result<Self, ActivityScheduleError> {
        if windows.is_empty() || windows.len() > MAX_ACTIVITY_WINDOWS {
            return Err(ActivityScheduleError::WindowCount);
        }
        windows.sort_unstable_by_key(|window| window.start);
        if windows
            .windows(2)
            .any(|pair| pair[0].start + pair[0].duration > pair[1].start)
        {
            return Err(ActivityScheduleError::Overlap);
        }
        let last = windows.last().expect("nonempty validated windows");
        if last.start + last.duration > windows[0].start + ACTIVITY_WEEK_SECONDS {
            return Err(ActivityScheduleError::Overlap);
        }
        Ok(Self { seed, windows })
    }

    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    pub fn windows(&self) -> &[ActivityWindow] {
        &self.windows
    }

    /// Evaluates only the current time; never replays missed boundary transitions.
    pub fn decision_at(
        &self,
        network: NetworkId,
        at: WallTime,
    ) -> Result<ActivityDecision, ActivityScheduleError> {
        let now = at.unix_seconds();
        if WallTime::from_unix_seconds(now).is_none() {
            return Err(ActivityScheduleError::InvalidTime);
        }

        let week_seconds = i64::from(ACTIVITY_WEEK_SECONDS);
        let week = (now + UNIX_EPOCH_WEEK_OFFSET).div_euclid(week_seconds);
        let mut active = false;
        let mut next = None;
        for occurrence in (week - 1)..=(week + 1) {
            let monday = occurrence * week_seconds - UNIX_EPOCH_WEEK_OFFSET;
            for window in &self.windows {
                let nominal = monday + i64::from(window.start);
                let start = nominal + i64::from(self.jitter(network, occurrence, *window, false));
                let end = nominal + i64::from(window.duration)
                    - i64::from(self.jitter(network, occurrence, *window, true));
                active |= start <= now && now < end;
                for boundary in [start, end] {
                    if boundary > now && next.is_none_or(|previous| boundary < previous) {
                        next = Some(boundary);
                    }
                }
            }
        }

        Ok(ActivityDecision {
            active,
            next_boundary: next.and_then(WallTime::from_unix_seconds),
        })
    }

    fn jitter(
        &self,
        network: NetworkId,
        occurrence: i64,
        window: ActivityWindow,
        end: bool,
    ) -> u32 {
        let maximum = if end {
            window.end_jitter
        } else {
            window.start_jitter
        };
        if maximum == 0 {
            return 0;
        }
        let mut hash = Sha256::new();
        hash.update(b"i2pr-irc-activity-window-v1\0");
        hash.update(self.seed);
        hash.update(network.0.to_be_bytes());
        hash.update(occurrence.to_be_bytes());
        hash.update(window.start.to_be_bytes());
        hash.update(window.duration.to_be_bytes());
        hash.update(window.start_jitter.to_be_bytes());
        hash.update(window.end_jitter.to_be_bytes());
        hash.update([u8::from(end)]);
        let digest = hash.finalize();
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&digest[..8]);
        (u64::from_be_bytes(bytes) % (u64::from(maximum) + 1)) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VirtualWallClock, WallClock};

    const MONDAY: i64 = -UNIX_EPOCH_WEEK_OFFSET;
    const WEEK: i64 = ACTIVITY_WEEK_SECONDS as i64;
    const NETWORK: NetworkId = NetworkId(1);

    fn window(start: u32, duration: u32) -> ActivityWindow {
        ActivityWindow::new(start, duration, 0, 0).unwrap()
    }

    fn schedule(windows: Vec<ActivityWindow>) -> ActivitySchedule {
        ActivitySchedule::new([7; 32], windows).unwrap()
    }

    fn at(schedule: &ActivitySchedule, seconds: i64) -> ActivityDecision {
        schedule.decision_at(NETWORK, WallTime(seconds)).unwrap()
    }

    #[test]
    fn validates_bounds_and_cyclic_overlap() {
        for values in [
            (ACTIVITY_WEEK_SECONDS, 1, 0, 0),
            (0, 0, 0, 0),
            (0, ACTIVITY_WEEK_SECONDS + 1, 0, 0),
            (0, 100, 50, 50),
            (0, ACTIVITY_WEEK_SECONDS, MAX_ACTIVITY_JITTER_SECONDS + 1, 0),
        ] {
            assert_eq!(
                ActivityWindow::new(values.0, values.1, values.2, values.3),
                Err(ActivityScheduleError::InvalidWindow)
            );
        }
        assert_eq!(
            ActivitySchedule::new([0; 32], vec![]),
            Err(ActivityScheduleError::WindowCount)
        );
        assert_eq!(
            ActivitySchedule::new([0; 32], vec![window(0, 1); MAX_ACTIVITY_WINDOWS + 1]),
            Err(ActivityScheduleError::WindowCount)
        );
        assert_eq!(
            ActivitySchedule::new([0; 32], vec![window(10, 10), window(19, 3)]),
            Err(ActivityScheduleError::Overlap)
        );
        assert_eq!(
            ActivitySchedule::new(
                [0; 32],
                vec![window(ACTIVITY_WEEK_SECONDS - 10, 20), window(9, 1)]
            ),
            Err(ActivityScheduleError::Overlap)
        );
        assert!(
            ActivitySchedule::new(
                [0; 32],
                vec![window(10, 1), window(ACTIVITY_WEEK_SECONDS - 10, 20)]
            )
            .is_ok()
        );
    }

    #[test]
    fn half_open_utc_windows_include_overnight_and_previous_week() {
        let schedule = schedule(vec![window(ACTIVITY_WEEK_SECONDS - 5, 10), window(10, 5)]);
        for (offset, active, next) in [
            (-6, false, -5),
            (-5, true, 5),
            (0, true, 5),
            (4, true, 5),
            (5, false, 10),
            (10, true, 15),
            (15, false, WEEK - 5),
        ] {
            let decision = at(&schedule, MONDAY + offset);
            assert_eq!(decision.active, active);
            assert_eq!(decision.next_boundary, Some(WallTime(MONDAY + next)));
        }
    }

    #[test]
    fn injected_wall_clock_and_restart_recompute_stable_occurrence() {
        let jittered = ActivityWindow::new(UNIX_EPOCH_WEEK_OFFSET as u32, 200, 70, 60).unwrap();
        let schedule = schedule(vec![jittered]);
        let clock = VirtualWallClock::default();
        let first = schedule.decision_at(NETWORK, clock.now()).unwrap();
        let start = if first.active {
            0
        } else {
            first.next_boundary.unwrap().unix_seconds()
        };
        assert!((0..=70).contains(&start));
        clock.advance(start).unwrap();
        let decision = schedule.decision_at(NETWORK, clock.now()).unwrap();
        assert!(decision.active);
        let end = decision.next_boundary.unwrap().unix_seconds();
        assert!((140..=200).contains(&end));

        let restored =
            ActivitySchedule::new(*schedule.seed(), schedule.windows().to_vec()).unwrap();
        assert_eq!(
            restored.decision_at(NETWORK, clock.now()).unwrap(),
            decision
        );
        assert!(at(&restored, end - 1).active);
        assert!(!at(&restored, end).active);

        clock.advance(WEEK + 100 - start).unwrap();
        let future = restored.decision_at(NETWORK, clock.now()).unwrap();
        assert!(future.active);
        assert!((WEEK + 140..=WEEK + 200).contains(&future.next_boundary.unwrap().0));
    }

    #[test]
    fn identity_and_week_are_in_the_jitter_domain() {
        let w = ActivityWindow::new(0, 10_000, 1000, 1000).unwrap();
        let schedule = schedule(vec![w]);
        let offsets = [
            schedule.jitter(NetworkId(1), 0, w, false),
            schedule.jitter(NetworkId(1), 0, w, true),
            schedule.jitter(NetworkId(2), 0, w, false),
            schedule.jitter(NetworkId(1), 1, w, false),
        ];
        assert_eq!(offsets, [486, 918, 462, 544]);
    }

    #[test]
    fn adjacent_windows_are_allowed_but_invalid_time_is_rejected() {
        let schedule = schedule(vec![window(10, 10), window(0, 10)]);
        assert!(at(&schedule, MONDAY + 10).active);
        assert_eq!(
            at(&schedule, MONDAY + 10).next_boundary,
            Some(WallTime(MONDAY + 20))
        );
        assert_eq!(
            schedule.decision_at(NETWORK, WallTime(i64::MIN)),
            Err(ActivityScheduleError::InvalidTime)
        );
    }
}
