pub mod capture;
pub mod error;
pub mod vad;
pub mod wav;

pub use capture::{PipeWireRecorder, check_pipewire_available, resolved_pipewire_socket};
pub use error::{AudioError, Result};
pub use vad::{
    DEFAULT_LOUD_THRESHOLD, DEFAULT_MAX_UTTERANCE_BLOCKS, DEFAULT_ONSET_BLOCKS,
    DEFAULT_PAUSE_BLOCKS, DEFAULT_PRE_ROLL_BLOCKS, DEFAULT_PREPARE_LEAD_BLOCKS, PttBuffer,
    VadConfig, VadEvent, VadSegmenter, block_rms, is_loud,
};
pub use wav::{
    BITS_PER_SAMPLE, BLOCK_BYTES, BLOCK_DURATION_MS, BLOCK_SAMPLES, CHANNELS, SAMPLE_RATE,
    WAV_HEADER_BYTES, encode_wav_16k_mono,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn constant_block(sample: i16) -> Vec<u8> {
        let mut buf = Vec::with_capacity(BLOCK_BYTES);
        let bytes = sample.to_le_bytes();
        for _ in 0..BLOCK_SAMPLES {
            buf.extend_from_slice(&bytes);
        }
        buf
    }

    fn alternating_block(amplitude: i16) -> Vec<u8> {
        let mut buf = Vec::with_capacity(BLOCK_BYTES);
        let pos = amplitude.to_le_bytes();
        let neg = (-amplitude).to_le_bytes();
        for i in 0..BLOCK_SAMPLES {
            buf.extend_from_slice(if i % 2 == 0 { &pos } else { &neg });
        }
        buf
    }

    #[test]
    fn block_rms_and_is_loud_exact_math() {
        assert_eq!(block_rms(&[]), 0.0);
        assert_eq!(block_rms(&[0xFF]), 0.0);

        let silent = constant_block(0);
        assert_eq!(block_rms(&silent), 0.0);
        assert!(!is_loud(&silent, DEFAULT_LOUD_THRESHOLD));

        let quiet = constant_block(200);
        assert!((block_rms(&quiet) - 200.0).abs() < 1e-3);
        assert!(!is_loud(&quiet, DEFAULT_LOUD_THRESHOLD));

        let loud = alternating_block(1000);
        assert!((block_rms(&loud) - 1000.0).abs() < 1e-3);
        assert!(is_loud(&loud, DEFAULT_LOUD_THRESHOLD));

        // Full-scale i16::MIN must not overflow
        let full_scale = constant_block(i16::MIN);
        assert!((block_rms(&full_scale) - 32768.0).abs() < 1.0);
    }

    #[test]
    fn encode_wav_16k_mono_writes_exact_44_byte_header() {
        let pcm = alternating_block(500);
        let wav = encode_wav_16k_mono(&pcm);
        assert_eq!(wav.len(), WAV_HEADER_BYTES + pcm.len());
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(wav[4..8].try_into().unwrap()),
            36 + pcm.len() as u32
        );
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()),
            pcm.len() as u32
        );
        assert_eq!(&wav[44..], pcm.as_slice());
    }

    #[test]
    fn vad_pre_roll_onset_prepare_once_and_pause_completion() {
        let mut vad = VadSegmenter::new();
        let quiet = constant_block(20);
        let loud = alternating_block(1200);

        // Push 20 quiet blocks with distinct markers in the last 14 so we can verify
        // the exact 14-block pre-roll ring buffer preserved syllable-0 context.
        for i in 0..20i16 {
            let marker = constant_block(i + 1); // RMS 1..=20 << 380
            assert_eq!(vad.push_block(&marker), None);
        }
        assert!(!vad.is_speaking());

        // Brief 3-block spike (< 4 onset blocks) followed by quiet must NOT start speech.
        for _ in 0..3 {
            assert_eq!(vad.push_block(&loud), None);
        }
        assert_eq!(vad.push_block(&quiet), None);
        assert!(!vad.is_speaking());

        // Push 14 distinct pre-roll blocks (markers 100..=113, all < 380)
        for i in 0..14i16 {
            let marker = constant_block(100 + i);
            assert_eq!(vad.push_block(&marker), None);
        }

        // 4 consecutive loud blocks trigger SpeechStarted on block 4
        assert_eq!(vad.push_block(&loud), None);
        assert_eq!(vad.push_block(&loud), None);
        assert_eq!(vad.push_block(&loud), None);
        assert_eq!(vad.push_block(&loud), Some(VadEvent::SpeechStarted));
        assert!(vad.is_speaking());
        // 14 pre-roll + 4 onset = 18 blocks
        assert_eq!(vad.current_blocks(), 18);

        // 5 quiet blocks -> no prepare yet (prepare is at pause_blocks - 7 = 6)
        for _ in 0..5 {
            assert_eq!(vad.push_block(&quiet), None);
        }
        // 6th quiet block -> emits PrepareCapture!
        assert_eq!(vad.push_block(&quiet), Some(VadEvent::PrepareCapture));

        // Speaker resumes talking briefly, then pauses again -> PrepareCapture MUST NOT re-emit!
        assert_eq!(vad.push_block(&loud), None);
        assert_eq!(vad.push_block(&loud), None);

        for q in 1..=12 {
            assert_eq!(
                vad.push_block(&quiet),
                None,
                "quiet block {q} after resume should not emit PrepareCapture again"
            );
        }
        // 13th consecutive quiet block completes the utterance with WAV bytes
        let event = vad.push_block(&quiet);
        let wav = match event {
            Some(VadEvent::UtteranceComplete(w)) => w,
            other => panic!("expected UtteranceComplete, got {other:?}"),
        };
        assert!(!vad.is_speaking());

        // Total blocks: 14 pre-roll + 4 onset + 6 quiet + 2 loud + 13 quiet = 39 blocks
        assert_eq!(wav.len(), WAV_HEADER_BYTES + 39 * BLOCK_BYTES);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");

        // Verify the very first sample in the WAV is our first pre-roll marker (100)!
        let first_sample = i16::from_le_bytes([wav[44], wav[45]]);
        assert_eq!(first_sample, 100);
        // Verify the 14th pre-roll block starts with marker 113!
        let pre14_offset = 44 + 13 * BLOCK_BYTES;
        let last_preroll_sample =
            i16::from_le_bytes([wav[pre14_offset], wav[pre14_offset + 1]]);
        assert_eq!(last_preroll_sample, 113);
    }

    #[test]
    fn vad_30s_hard_cap_auto_emits_utterance_complete() {
        let mut vad = VadSegmenter::new();
        let loud = alternating_block(900);

        // 4 onset blocks -> SpeechStarted (4 blocks buffered, no pre-roll)
        for _ in 0..3 {
            assert_eq!(vad.push_block(&loud), None);
        }
        assert_eq!(vad.push_block(&loud), Some(VadEvent::SpeechStarted));

        // Next 1,495 loud blocks -> still speaking (total = 1,499 blocks)
        for _ in 0..(DEFAULT_MAX_UTTERANCE_BLOCKS - 5) {
            assert_eq!(vad.push_block(&loud), None);
        }
        assert!(vad.is_speaking());
        assert_eq!(vad.current_blocks(), DEFAULT_MAX_UTTERANCE_BLOCKS - 1);

        // Block 1,500 (30.0 s) auto-emits UtteranceComplete!
        let wav = match vad.push_block(&loud) {
            Some(VadEvent::UtteranceComplete(w)) => w,
            other => panic!("expected 30s hard-cap UtteranceComplete, got {other:?}"),
        };
        assert!(!vad.is_speaking());
        assert_eq!(
            wav.len(),
            WAV_HEADER_BYTES + DEFAULT_MAX_UTTERANCE_BLOCKS * BLOCK_BYTES
        );
    }

    #[test]
    fn ptt_buffer_accumulates_and_encodes_wav() {
        let mut ptt = PttBuffer::with_max_blocks(3);
        let b = alternating_block(600);
        assert!(ptt.is_empty());
        assert!(ptt.push_block(&b));
        assert!(ptt.push_block(&b));
        assert!(ptt.push_block(&b));
        assert!(!ptt.push_block(&b)); // cap reached
        assert_eq!(ptt.len_blocks(), 3);
        assert_eq!(ptt.duration_ms(), 60);

        let wav = ptt.finish_wav();
        assert_eq!(wav.len(), WAV_HEADER_BYTES + 3 * BLOCK_BYTES);
        assert_eq!(&wav[0..4], b"RIFF");
    }

    #[test]
    fn vad_supports_back_to_back_utterances_and_manual_flush() {
        let mut vad = VadSegmenter::new();
        let quiet = constant_block(10);
        let loud = alternating_block(1000);

        // Idle flush returns None
        assert_eq!(vad.flush(), None);

        // First utterance completes normally
        for _ in 0..4 {
            let _ = vad.push_block(&loud);
        }
        assert!(vad.is_speaking());
        let mut saw_prepare = false;
        let mut saw_complete = false;
        for _ in 0..DEFAULT_PAUSE_BLOCKS {
            match vad.push_block(&quiet) {
                Some(VadEvent::PrepareCapture) => saw_prepare = true,
                Some(VadEvent::UtteranceComplete(w)) => {
                    assert!(w.len() > WAV_HEADER_BYTES);
                    saw_complete = true;
                }
                _ => {}
            }
        }
        assert!(saw_prepare);
        assert!(saw_complete);
        assert!(!vad.is_speaking());

        // Second utterance starts cleanly and can be manually flushed mid-speech
        for _ in 0..3 {
            assert_eq!(vad.push_block(&loud), None);
        }
        assert_eq!(vad.push_block(&loud), Some(VadEvent::SpeechStarted));
        assert_eq!(vad.push_block(&loud), None);
        let flushed = vad.flush().expect("flushed wav");
        assert_eq!(flushed.len(), WAV_HEADER_BYTES + 5 * BLOCK_BYTES);
        assert!(!vad.is_speaking());
    }

    #[tokio::test]
    #[ignore = "requires live PipeWire audio daemon"]
    async fn live_pipewire_recorder_reads_exact_640_byte_blocks() {
        assert!(check_pipewire_available());
        let mut rec = PipeWireRecorder::start().unwrap();
        let b1 = tokio::time::timeout(std::time::Duration::from_secs(3), rec.next_block())
            .await
            .expect("block 1 timed out")
            .expect("block 1 eof");
        let b2 = tokio::time::timeout(std::time::Duration::from_secs(3), rec.next_block())
            .await
            .expect("block 2 timed out")
            .expect("block 2 eof");
        assert_eq!(b1.len(), BLOCK_BYTES);
        assert_eq!(b2.len(), BLOCK_BYTES);
        rec.stop().await;
    }
}
