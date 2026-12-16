use restream_core::codec::AAC_SAMPLE_RATES;

use super::codec::{AscBitReader, flv_aac_sequence_header_asc};

/// The sample rate and channel count an FLV AAC AudioSpecificConfig declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AacSequenceConfig {
    pub(super) sample_rate: u32,
    pub(super) channels: u32,
}

pub(super) fn aac_sequence_header_config(payload: &[u8]) -> Option<AacSequenceConfig> {
    let asc = flv_aac_sequence_header_asc(payload)?;
    let mut bits = AscBitReader::new(asc);
    let aot = bits.read(5)?;
    if aot == 0 {
        return None;
    }
    if aot == 31 {
        bits.read(6)?;
    }
    let frequency_index = bits.read(4)?;
    let sample_rate = match frequency_index {
        0..=12 => *AAC_SAMPLE_RATES.get(usize::try_from(frequency_index).ok()?)?,
        15 => bits.read(24)?,
        _ => return None,
    };
    if sample_rate == 0 {
        return None;
    }
    let channel_config = usize::try_from(bits.read(4)?).ok()?;
    let channels = match channel_config {
        0 => return None,
        7 => 8,
        count => u32::try_from(count).ok()?,
    };
    Some(AacSequenceConfig {
        sample_rate,
        channels,
    })
}
