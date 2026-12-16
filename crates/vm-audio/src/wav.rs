pub const SAMPLE_RATE: u32 = 16_000;
pub const CHANNELS: u16 = 1;
pub const BITS_PER_SAMPLE: u16 = 16;
pub const BLOCK_DURATION_MS: u32 = 20;
pub const BLOCK_SAMPLES: usize = 320;
pub const BLOCK_BYTES: usize = 640;
pub const WAV_HEADER_BYTES: usize = 44;

/// Encodes raw 16 kHz mono signed 16-bit little-endian PCM bytes into a standard
/// RIFF/WAVE container with an exact 44-byte canonical PCM header.
pub fn encode_wav_16k_mono(pcm16_le: &[u8]) -> Vec<u8> {
    let data_len = u32::try_from(pcm16_le.len()).unwrap_or(u32::MAX - 36);
    let riff_size = 36u32.saturating_add(data_len);
    let byte_rate: u32 = SAMPLE_RATE * u32::from(CHANNELS) * u32::from(BITS_PER_SAMPLE / 8);
    let block_align: u16 = CHANNELS * (BITS_PER_SAMPLE / 8);

    let mut out = Vec::with_capacity(WAV_HEADER_BYTES + pcm16_le.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (PCM)
    out.extend_from_slice(&CHANNELS.to_le_bytes());
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm16_le[..data_len as usize]);
    out
}
