use plist::Dictionary;

use super::integer;
use crate::packet::BUFFERED_SEQUENCES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramePosition {
    pub sequence: u32,
    pub rtp_time: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flush {
    pub from: Option<FramePosition>,
    pub until: Option<FramePosition>,
}

impl Flush {
    pub fn contains(&self, position: FramePosition, buffered: bool) -> bool {
        self.from
            .is_none_or(|p| reached(position.sequence, p, buffered))
            && !self
                .until
                .is_some_and(|p| reached(position.sequence, p, buffered))
    }

    pub(super) fn buffered(d: &Dictionary) -> Option<Self> {
        let point = |seq, ts| {
            Some(FramePosition {
                sequence: integer(d, seq)? as u32 % BUFFERED_SEQUENCES,
                rtp_time: integer(d, ts)? as u32,
            })
        };
        let from = if d.contains_key("flushFromSeq") || d.contains_key("flushFromTS") {
            Some(point("flushFromSeq", "flushFromTS")?)
        } else {
            None
        };
        Some(Self {
            from,
            until: Some(point("flushUntilSeq", "flushUntilTS")?),
        })
    }

    pub(super) fn immediate(info: Option<&str>) -> Self {
        let until = info.and_then(|s| {
            let field = |key| {
                s.split(';')
                    .filter_map(|item| item.trim().split_once('='))
                    .find(|(k, _)| *k == key)?
                    .1
                    .parse()
                    .ok()
            };
            Some(FramePosition {
                sequence: field("seq")?,
                rtp_time: field("rtptime")?,
            })
        });
        Self { from: None, until }
    }
}

fn reached(sequence: u32, point: FramePosition, buffered: bool) -> bool {
    let modulus = if buffered {
        BUFFERED_SEQUENCES
    } else {
        1 << 16
    };
    sequence.wrapping_sub(point.sequence) % modulus < modulus / 2
}

#[derive(Default)]
pub(super) struct Flushes(Vec<Flush>);

impl Flushes {
    pub fn push(&mut self, flush: Flush) -> bool {
        if flush.from.is_none() {
            self.0.clear()
        }
        if self.0.len() >= 64 {
            return false;
        }
        if flush.until.is_some() {
            self.0.push(flush)
        }
        true
    }

    pub fn discard(&mut self, seq: u32, buffered: bool) -> bool {
        let reached = |p| reached(seq, p, buffered);
        let mut discard = false;
        self.0.retain(|flush| {
            if flush.until.is_some_and(reached) {
                return false;
            }
            discard |= flush.from.is_none_or(reached);
            true
        });
        discard
    }
}
