use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use plist::Dictionary;

use super::integer;
use crate::ptp::{Peer, PtpTime, Timebase, Timing};

#[derive(Debug, Clone, Copy)]
pub(super) struct Anchor {
    pub rtp: u32,
    pub network: PtpTime,
    pub clock: u64,
    pub rate: f64,
}

impl Anchor {
    pub fn parse(d: &Dictionary) -> Option<Option<Self>> {
        let rate = d
            .get("rate")?
            .as_real()
            .or_else(|| integer(d, "rate").map(|r| r as i64 as f64))?;
        if rate == 0.0 {
            return Some(None);
        }
        if !rate.is_finite() || rate < 0.0 {
            return None;
        }
        let fraction =
            (u128::from(integer(d, "networkTimeFrac")?) * 1_000_000_000).div_ceil(1 << 64);
        let nanos = integer(d, "networkTimeSecs")?
            .checked_mul(1_000_000_000)?
            .checked_add(fraction as u64)?;
        Some(Some(Self {
            rtp: integer(d, "rtpTime")? as u32,
            network: PtpTime { nanos },
            clock: integer(d, "networkTimeTimelineID")?,
            rate,
        }))
    }

    pub fn sync(packet: &[u8]) -> Option<Self> {
        if packet.len() < 28 || packet[1] != 0xd7 {
            return None;
        }
        Some(Self {
            rtp: u32::from_be_bytes(packet[4..8].try_into().ok()?)
                .wrapping_sub(crate::session::ASSUMED_AUDIO_LATENCY),
            network: PtpTime {
                nanos: u64::from_be_bytes(packet[8..16].try_into().ok()?),
            },
            clock: u64::from_be_bytes(packet[20..28].try_into().ok()?),
            rate: 1.0,
        })
    }

    fn at(&self, base: Timebase, sample_rate: u32, rtp: u32) -> Option<Instant> {
        if base.timeline().clock.as_u64() != self.clock {
            return None;
        }
        let frames = rtp.wrapping_sub(self.rtp) as i32;
        let offset = (f64::from(frames) * 1e9 / (f64::from(sample_rate) * self.rate)).round();
        let nanos = i128::from(self.network.nanos)
            .checked_add(offset as i128)?
            .try_into()
            .ok()?;
        base.host(PtpTime { nanos })
    }
}

#[derive(Clone)]
pub struct Presentation {
    peer: Weak<Peer>,
    sample_rate: u32,
    anchor: Arc<Mutex<Option<Anchor>>>,
}

impl Presentation {
    pub(super) fn new(peer: &Arc<Peer>, sample_rate: u32) -> Self {
        Self {
            peer: Arc::downgrade(peer),
            sample_rate,
            anchor: Arc::default(),
        }
    }

    pub(super) fn with_sample_rate(&self, sample_rate: u32) -> Self {
        Self {
            sample_rate,
            ..self.clone()
        }
    }

    pub fn at(&self, rtp_time: u32) -> Option<Instant> {
        let anchor = (*self.anchor.lock().unwrap())?;
        let Timing::Settled(base) = self.peer.upgrade()?.timing() else {
            return None;
        };
        anchor.at(base, self.sample_rate, rtp_time)
    }

    pub(super) fn set(&self, anchor: Option<Anchor>) -> bool {
        let previous = std::mem::replace(&mut *self.anchor.lock().unwrap(), anchor);
        previous.map(|a| a.rate) != anchor.map(|a| a.rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptp::{ClockIdentity, Timeline};
    use std::time::Duration;

    #[test]
    fn an_anchor_tracks_the_estimated_rate_on_its_own_clock_only() {
        let host = Instant::now();
        let anchor = Anchor {
            rtp: 120,
            network: PtpTime {
                nanos: 100_000_000_000,
            },
            clock: 1,
            rate: 1.0,
        };
        let base = |clock: u64, rate| {
            Timebase::new(
                Timeline {
                    clock: ClockIdentity(clock.to_be_bytes()),
                    epoch: 0,
                },
                host,
                anchor.network,
                rate,
            )
            .unwrap()
        };
        assert_eq!(anchor.at(base(2, 1.0), 48000, 120), None);
        assert_eq!(
            anchor.at(base(1, 1.0), 48000, 480_168),
            Some(host + Duration::from_secs(10) + Duration::from_millis(1))
        );
        assert_eq!(
            anchor.at(base(1, 1.0001), 48000, 480_168),
            Some(host + Duration::from_secs(10))
        );
        assert_eq!(
            anchor.at(base(1, 1.0), 48000, 120u32.wrapping_sub(48000)),
            host.checked_sub(Duration::from_secs(1))
        );
    }
}
