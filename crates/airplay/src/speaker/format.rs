use plist::Dictionary;

use super::integer;
use crate::airplay2::ALAC_44100_16_2;

pub(super) const BUFFERED_FORMATS: u64 = ALAC_44100_16_2 | (1 << 21) | (1 << 22) | (1 << 23);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderConfig {
    AacLc { audio_specific_config: [u8; 2] },
    Alac { magic_cookie: [u8; 24] },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub(super) code: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub samples_per_frame: u32,
    pub decoder: DecoderConfig,
}

impl AudioFormat {
    pub(super) fn parse(d: &Dictionary, buffered: bool) -> Option<Self> {
        let code = integer(d, "audioFormat").or_else(|| (!buffered).then_some(ALAC_44100_16_2))?;
        if !buffered && code != ALAC_44100_16_2 {
            return None;
        }
        let format = Self::new(code, integer(d, "spf"))?;
        if integer(d, "sr").is_some_and(|sr| sr != u64::from(format.sample_rate)) {
            return None;
        }
        Some(format)
    }

    #[cfg(feature = "test-support")]
    pub fn aac_lc(sample_rate: u32) -> Self {
        Self::new(
            match sample_rate {
                44100 => 1 << 22,
                48000 => 1 << 23,
                _ => panic!("unsupported AAC rate"),
            },
            None,
        )
        .unwrap()
    }

    pub(super) fn new(code: u64, spf: Option<u64>) -> Option<Self> {
        if !code.is_power_of_two() || code & BUFFERED_FORMATS == 0 {
            return None;
        }
        let bit = code.trailing_zeros();
        let sample_rate: u32 = if matches!(bit, 18 | 22) {
            44_100
        } else {
            48_000
        };
        let channels = 2;
        let samples_per_frame: u32 = spf
            .unwrap_or(match bit {
                18 => 352,
                21 => 4096,
                _ => 1024,
            })
            .try_into()
            .ok()?;
        if !(1..=65536).contains(&samples_per_frame) {
            return None;
        }
        let decoder = if bit >= 22 {
            let frame_length_flag = match samples_per_frame {
                1024 => 0,
                960 => 4,
                _ => return None,
            };
            let frequency = if sample_rate == 44_100 { 4 } else { 3 };
            DecoderConfig::AacLc {
                audio_specific_config: [
                    0x10 | (frequency >> 1),
                    (frequency << 7) | (channels << 3) | frame_length_flag,
                ],
            }
        } else {
            let depth = if bit == 18 { 16 } else { 24 };
            let mut magic_cookie = [0; 24];
            magic_cookie[..4].copy_from_slice(&samples_per_frame.to_be_bytes());
            magic_cookie[4..12].copy_from_slice(&[0, depth, 40, 10, 14, channels, 0, 255]);
            magic_cookie[20..].copy_from_slice(&sample_rate.to_be_bytes());
            DecoderConfig::Alac { magic_cookie }
        };
        Some(Self {
            code,
            sample_rate,
            channels,
            samples_per_frame,
            decoder,
        })
    }
}
