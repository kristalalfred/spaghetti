//! Claude: the host clock every timestamp in the engine is in. On Apple
//! platforms it is mach absolute time, which Core Audio stamps
//! `AudioTimeStamp::mHostTime` with on macOS and iOS alike; iOS has no
//! `AudioGetCurrentHostTime`, so the engine reads the clock itself. On
//! Windows it is the performance counter, which WASAPI stamps its positions
//! with in 100 ns units.

use std::ops::{Add, Sub};
use std::time::{Duration, Instant};

#[cfg(target_vendor = "apple")]
mod clock {
    use std::sync::OnceLock;

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }

    /// Claude: nanoseconds are ticks times `numer / denom`.
    pub fn ratio() -> (u64, u64) {
        static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
        *TIMEBASE.get_or_init(|| {
            let mut info = Timebase { numer: 0, denom: 0 };
            let status = unsafe { mach_timebase_info(&mut info) };
            assert!(
                status == 0 && info.numer > 0 && info.denom > 0,
                "mach_timebase_info failed: {status}"
            );
            (u64::from(info.numer), u64::from(info.denom))
        })
    }

    pub fn now() -> u64 {
        unsafe { mach_absolute_time() }
    }
}

#[cfg(windows)]
mod clock {
    use std::sync::OnceLock;

    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

    /// Claude: nanoseconds are ticks times `numer / denom`.
    pub fn ratio() -> (u64, u64) {
        static FREQUENCY: OnceLock<u64> = OnceLock::new();
        let frequency = *FREQUENCY.get_or_init(|| {
            let mut frequency = 0i64;
            unsafe { QueryPerformanceFrequency(&mut frequency) }
                .expect("QueryPerformanceFrequency failed");
            assert!(frequency > 0, "the performance counter has no frequency");
            frequency as u64
        });
        (1_000_000_000, frequency)
    }

    pub fn now() -> u64 {
        let mut ticks = 0i64;
        let _ = unsafe { QueryPerformanceCounter(&mut ticks) };
        ticks as u64
    }
}

use clock::ratio;

/// Claude: the host time now, in ticks.
pub fn now() -> u64 {
    clock::now()
}

pub fn sample(at: Instant, frequency: f64) -> (u64, u64) {
    let before = Instant::now();
    let now = now();
    let after = Instant::now();
    // Codex: the midpoint bounds sampling error by half the bracket plus one host tick.
    let anchor = before + after.duration_since(before) / 2;
    (now, host_ticks(at, anchor, now, frequency))
}

fn host_ticks(play_at: Instant, anchor: Instant, now: u64, frequency: f64) -> u64 {
    if let Some(ahead) = play_at.checked_duration_since(anchor) {
        now.saturating_add((ahead.as_secs_f64() * frequency).round() as u64)
    } else {
        now.saturating_sub(
            (anchor.duration_since(play_at).as_secs_f64() * frequency).round() as u64,
        )
    }
}

pub fn ticks_per_second() -> f64 {
    let (numer, denom) = ratio();
    1e9 * denom as f64 / numer as f64
}

pub fn to_nanos(ticks: u64) -> u64 {
    let (numer, denom) = ratio();
    (u128::from(ticks) * u128::from(numer) / u128::from(denom)) as u64
}

pub fn from_nanos(nanos: u64) -> u64 {
    let (numer, denom) = ratio();
    (u128::from(nanos) * u128::from(denom) / u128::from(numer)) as u64
}

/// Claude: an instant on the host clock, as Core Audio stamps it in
/// `AudioTimeStamp::mHostTime`. Program inputs and outputs take their
/// capture and playback times in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostTime(u64);

impl HostTime {
    pub fn now() -> Self {
        Self(now())
    }

    pub const fn from_ticks(ticks: u64) -> Self {
        Self(ticks)
    }

    pub const fn ticks(self) -> u64 {
        self.0
    }
}

impl Add<Duration> for HostTime {
    type Output = Self;

    fn add(self, duration: Duration) -> Self {
        Self(
            self.0
                .saturating_add(from_nanos(duration.as_nanos() as u64)),
        )
    }
}

impl Sub<Duration> for HostTime {
    type Output = Self;

    fn sub(self, duration: Duration) -> Self {
        Self(
            self.0
                .saturating_sub(from_nanos(duration.as_nanos() as u64)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instant_conversion_preserves_future_and_past_offsets() {
        let anchor = Instant::now();
        let now = (1u64 << 56) + 77;
        for frequency in [24_000_000.0, 1_000_000_000.0] {
            let delta = Duration::from_secs(2);
            let ticks = (2.0 * frequency) as u64;
            assert_eq!(
                host_ticks(anchor + delta, anchor, now, frequency),
                now + ticks
            );
            assert_eq!(
                host_ticks(anchor - delta, anchor, now, frequency),
                now - ticks
            );
        }
    }

    #[test]
    fn nanos_round_trip_through_ticks() {
        let ticks = now();
        let back = from_nanos(to_nanos(ticks));
        assert!(ticks.abs_diff(back) <= 1, "{ticks} came back as {back}");
        let second = from_nanos(1_000_000_000) as f64;
        assert!((second - ticks_per_second()).abs() <= 1.0);
    }

    #[test]
    fn durations_move_host_times_by_their_length() {
        let at = HostTime::from_ticks(1 << 40);
        let later = at + Duration::from_millis(250);
        assert_eq!(later - Duration::from_millis(250), at);
        let ticks = (later.ticks() - at.ticks()) as f64;
        assert!((ticks / ticks_per_second() - 0.25).abs() < 1e-6);
    }
}
