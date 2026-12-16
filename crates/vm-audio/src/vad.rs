use crate::wav::{BLOCK_BYTES, BLOCK_DURATION_MS, encode_wav_16k_mono};
use std::collections::VecDeque;

pub const DEFAULT_LOUD_THRESHOLD: f32 = 380.0;
pub const DEFAULT_PRE_ROLL_BLOCKS: usize = 14; // 280 ms
pub const DEFAULT_ONSET_BLOCKS: usize = 4; // 80 ms
pub const DEFAULT_PAUSE_BLOCKS: usize = 13; // 260 ms
pub const DEFAULT_PREPARE_LEAD_BLOCKS: usize = 7; // 140 ms before utterance end
pub const DEFAULT_MAX_UTTERANCE_BLOCKS: usize = 1_500; // 30 s

/// Computes root-mean-square amplitude over little-endian signed 16-bit PCM samples.
pub fn block_rms(pcm16_le: &[u8]) -> f32 {
    let samples = pcm16_le.as_chunks::<2>().0;
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&chunk| {
            let sample = i16::from_le_bytes(chunk) as f64;
            sample * sample
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Returns `true` when `block_rms(pcm16_le) >= threshold`.
pub fn is_loud(pcm16_le: &[u8], threshold: f32) -> bool {
    block_rms(pcm16_le) >= threshold
}

#[derive(Debug, Clone, PartialEq)]
pub struct VadConfig {
    pub loud_threshold: f32,
    pub pre_roll_blocks: usize,
    pub onset_blocks: usize,
    pub pause_blocks: usize,
    pub prepare_lead_blocks: usize,
    pub max_utterance_blocks: usize,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            loud_threshold: DEFAULT_LOUD_THRESHOLD,
            pre_roll_blocks: DEFAULT_PRE_ROLL_BLOCKS,
            onset_blocks: DEFAULT_ONSET_BLOCKS,
            pause_blocks: DEFAULT_PAUSE_BLOCKS,
            prepare_lead_blocks: DEFAULT_PREPARE_LEAD_BLOCKS,
            max_utterance_blocks: DEFAULT_MAX_UTTERANCE_BLOCKS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VadEvent {
    SpeechStarted,
    PrepareCapture,
    UtteranceComplete(Vec<u8>),
}

/// Pure, deterministic RMS voice-activity segmenter over 20 ms (`640`-byte) 16 kHz mono PCM16 blocks.
#[derive(Debug, Clone)]
pub struct VadSegmenter {
    config: VadConfig,
    pre_roll: VecDeque<Vec<u8>>,
    onset_buf: Vec<Vec<u8>>,
    speaking: bool,
    utterance_pcm: Vec<u8>,
    utterance_blocks: usize,
    quiet_streak: usize,
    prepare_emitted: bool,
}

impl Default for VadSegmenter {
    fn default() -> Self {
        Self::new()
    }
}

impl VadSegmenter {
    pub fn new() -> Self {
        Self::with_config(VadConfig::default())
    }

    pub fn with_config(config: VadConfig) -> Self {
        let pre_roll_cap = config.pre_roll_blocks;
        let onset_cap = config.onset_blocks.max(1);
        Self {
            config,
            pre_roll: VecDeque::with_capacity(pre_roll_cap),
            onset_buf: Vec::with_capacity(onset_cap),
            speaking: false,
            utterance_pcm: Vec::new(),
            utterance_blocks: 0,
            quiet_streak: 0,
            prepare_emitted: false,
        }
    }

    pub fn config(&self) -> &VadConfig {
        &self.config
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking
    }

    pub fn current_blocks(&self) -> usize {
        self.utterance_blocks
    }

    pub fn reset(&mut self) {
        self.pre_roll.clear();
        self.onset_buf.clear();
        self.speaking = false;
        self.utterance_pcm.clear();
        self.utterance_blocks = 0;
        self.quiet_streak = 0;
        self.prepare_emitted = false;
    }

    /// Feeds one 20 ms PCM16 block and returns any resulting `VadEvent`.
    pub fn push_block(&mut self, pcm16_le: &[u8]) -> Option<VadEvent> {
        self.push_block_with_rms(pcm16_le).1
    }

    /// Feeds one 20 ms PCM16 block, returning both the computed RMS level and any `VadEvent`.
    pub fn push_block_with_rms(&mut self, pcm16_le: &[u8]) -> (f32, Option<VadEvent>) {
        let rms = block_rms(pcm16_le);
        let loud = rms >= self.config.loud_threshold;

        if !self.speaking {
            if loud {
                self.onset_buf.push(pcm16_le.to_vec());
                let onset_needed = self.config.onset_blocks.max(1);
                if self.onset_buf.len() >= onset_needed {
                    self.speaking = true;
                    self.quiet_streak = 0;
                    self.prepare_emitted = false;
                    self.utterance_pcm.clear();
                    self.utterance_blocks = 0;

                    for pre in self.pre_roll.drain(..) {
                        self.utterance_pcm.extend_from_slice(&pre);
                        self.utterance_blocks += 1;
                    }
                    for onset in self.onset_buf.drain(..) {
                        self.utterance_pcm.extend_from_slice(&onset);
                        self.utterance_blocks += 1;
                    }
                    return (rms, Some(VadEvent::SpeechStarted));
                }
            } else {
                // Brief transient noise did not reach onset; fold it back into the pre-roll ring.
                let pre_roll_cap = self.config.pre_roll_blocks;
                for stale in self.onset_buf.drain(..) {
                    push_pre_roll_ring(&mut self.pre_roll, pre_roll_cap, stale);
                }
                push_pre_roll_ring(&mut self.pre_roll, pre_roll_cap, pcm16_le.to_vec());
            }
            return (rms, None);
        }

        // Currently speaking
        self.utterance_pcm.extend_from_slice(pcm16_le);
        self.utterance_blocks += 1;

        if loud {
            self.quiet_streak = 0;
            if self.config.max_utterance_blocks > 0
                && self.utterance_blocks >= self.config.max_utterance_blocks
            {
                let wav = self.finish_utterance();
                return (rms, Some(VadEvent::UtteranceComplete(wav)));
            }
            return (rms, None);
        }

        self.quiet_streak += 1;
        let pause_limit = self.config.pause_blocks.max(1);
        let hit_cap = self.config.max_utterance_blocks > 0
            && self.utterance_blocks >= self.config.max_utterance_blocks;

        if self.quiet_streak >= pause_limit || hit_cap {
            let wav = self.finish_utterance();
            return (rms, Some(VadEvent::UtteranceComplete(wav)));
        }

        let prepare_at = pause_limit.saturating_sub(self.config.prepare_lead_blocks);
        if !self.prepare_emitted && prepare_at > 0 && self.quiet_streak == prepare_at {
            self.prepare_emitted = true;
            return (rms, Some(VadEvent::PrepareCapture));
        }

        (rms, None)
    }

    /// Force-completes an in-progress utterance (e.g. on manual stop), returning WAV bytes
    /// if speech was active.
    pub fn flush(&mut self) -> Option<Vec<u8>> {
        if !self.speaking || self.utterance_pcm.is_empty() {
            self.reset();
            return None;
        }
        Some(self.finish_utterance())
    }

    fn finish_utterance(&mut self) -> Vec<u8> {
        let wav = encode_wav_16k_mono(&self.utterance_pcm);
        self.reset();
        wav
    }
}

fn push_pre_roll_ring(pre_roll: &mut VecDeque<Vec<u8>>, cap: usize, block: Vec<u8>) {
    if cap == 0 {
        return;
    }
    if pre_roll.len() >= cap {
        pre_roll.pop_front();
    }
    pre_roll.push_back(block);
}

/// Push-to-Talk accumulator for collecting 20 ms PCM16 blocks until `PttStop`.
#[derive(Debug, Clone)]
pub struct PttBuffer {
    pcm: Vec<u8>,
    blocks: usize,
    max_blocks: usize,
}

impl Default for PttBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl PttBuffer {
    pub fn new() -> Self {
        Self::with_max_blocks(DEFAULT_MAX_UTTERANCE_BLOCKS)
    }

    pub fn with_max_blocks(max_blocks: usize) -> Self {
        Self {
            pcm: Vec::with_capacity(BLOCK_BYTES * 64),
            blocks: 0,
            max_blocks: max_blocks.max(1),
        }
    }

    /// Appends one PCM16 block. Returns `false` if the cap was reached and the block was ignored.
    pub fn push_block(&mut self, pcm16_le: &[u8]) -> bool {
        if self.blocks >= self.max_blocks {
            return false;
        }
        self.pcm.extend_from_slice(pcm16_le);
        self.blocks += 1;
        true
    }

    pub fn is_empty(&self) -> bool {
        self.pcm.is_empty()
    }

    pub fn len_blocks(&self) -> usize {
        self.blocks
    }

    pub fn duration_ms(&self) -> u64 {
        self.blocks as u64 * u64::from(BLOCK_DURATION_MS)
    }

    pub fn finish_wav(self) -> Vec<u8> {
        encode_wav_16k_mono(&self.pcm)
    }
}
