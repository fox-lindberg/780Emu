//! Redbook PCM audio conversion and 50/15 µs de-emphasis IIR filter.
//! Converts 2352-byte raw CD sectors (little-endian 16-bit stereo) into f32 frames.

use crate::msf::RAW_SECTOR_BYTES;

/// First-order IIR filter implementing the standard CD-DA 50/15 µs de-emphasis curve at 44.1 kHz.
#[derive(Debug, Clone, Default)]
pub struct DeEmphasisFilter {
    x1_l: f32,
    y1_l: f32,
    x1_r: f32,
    y1_r: f32,
}

impl DeEmphasisFilter {
    // Bilinear-transformed 50/15 µs coefficients at Fs = 44100 Hz.
    const B0: f32 = 0.4535069;
    const B1: f32 = 0.1329862;
    const A1: f32 = -0.4135069;

    pub fn reset(&mut self) {
        self.x1_l = 0.0;
        self.y1_l = 0.0;
        self.x1_r = 0.0;
        self.y1_r = 0.0;
    }

    /// Applies de-emphasis in-place to interleaved stereo `[L, R, L, R, ...]` samples.
    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        for frame in samples.chunks_exact_mut(2) {
            let xl = frame[0];
            let yl = Self::B0 * xl + Self::B1 * self.x1_l - Self::A1 * self.y1_l;
            self.x1_l = xl;
            self.y1_l = yl;
            frame[0] = yl;

            let xr = frame[1];
            let yr = Self::B0 * xr + Self::B1 * self.x1_r - Self::A1 * self.y1_r;
            self.x1_r = xr;
            self.y1_r = yr;
            frame[1] = yr;
        }
    }
}

/// Converts a 2352-byte raw CD sector (588 stereo 16-bit signed LE frames) into interleaved f32.
/// Works identically for Redbook audio and raw Mode 1/2 data-track audio playback.
pub fn sector_to_pcm_f32(sector: &[u8; RAW_SECTOR_BYTES], out: &mut Vec<f32>, volume: f32) {
    out.clear();
    out.reserve(RAW_SECTOR_BYTES / 2);
    let scale = (1.0 / 32768.0) * volume;
    for chunk in sector.chunks_exact(4) {
        let l = i16::from_le_bytes([chunk[0], chunk[1]]) as f32 * scale;
        let r = i16::from_le_bytes([chunk[2], chunk[3]]) as f32 * scale;
        out.push(l);
        out.push(r);
    }
}
