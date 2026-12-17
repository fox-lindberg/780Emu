//! CD+G (CD+Graphics) R–W subchannel decoder.
//! Renders 300x216 RGBA8 frames from 96-byte raw subchannel packets (4 x 24-byte packs per sector).

use crate::msf::SUBCHANNEL_BYTES;

pub const CDG_WIDTH: usize = 300;
pub const CDG_HEIGHT: usize = 216;

const TILE_WIDTH: usize = 6;
const TILE_HEIGHT: usize = 12;
const CDG_COMMAND_MASK: u8 = 0x3F;
const CDG_COMMAND_CODE: u8 = 0x09;

/// Decodes CD+G graphics commands from R–W subchannels into a 300x216 RGBA framebuffer.
#[derive(Debug, Clone)]
pub struct CdgDecoder {
    /// 4-bit color indices (0..15) for each pixel.
    pixels: Vec<u8>,
    /// 16-entry RGBA palette (each entry [R, G, B, 255]).
    palette: [[u8; 4]; 16],
    /// Border color index.
    border_color: u8,
    /// Horizontal/vertical scroll offsets (0..5, 0..11).
    h_offset: u8,
    v_offset: u8,
    /// Flag indicating whether CD+G packs have been observed on the current disc.
    pub active: bool,
    /// Dirty flag for UI texture upload optimization.
    pub dirty: bool,
}

impl Default for CdgDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl CdgDecoder {
    pub fn new() -> Self {
        Self {
            pixels: vec![0; CDG_WIDTH * CDG_HEIGHT],
            palette: [[0, 0, 0, 255]; 16],
            border_color: 0,
            h_offset: 0,
            v_offset: 0,
            active: false,
            dirty: false,
        }
    }

    pub fn reset(&mut self) {
        self.pixels.fill(0);
        self.palette = [[0, 0, 0, 255]; 16];
        self.border_color = 0;
        self.h_offset = 0;
        self.v_offset = 0;
        self.active = false;
        self.dirty = true;
    }

    /// Processes a 96-byte raw P–W subchannel frame (4 interleaved CD+G packs of 24 bytes).
    pub fn process_raw_subchannel(&mut self, raw_sub: &[u8; SUBCHANNEL_BYTES]) {
        // In raw 96-byte subchannel, each byte's lower 6 bits (bits 5..0) are R..W.
        // 4 packs * 24 bytes = 96 bytes.
        for pack_idx in 0..4 {
            let start = pack_idx * 24;
            let pack = &raw_sub[start..start + 24];
            if (pack[0] & CDG_COMMAND_MASK) == CDG_COMMAND_CODE {
                self.active = true;
                self.process_pack(pack);
            }
        }
    }

    /// Renders the indexed framebuffer into an RGBA8 buffer (`CDG_WIDTH * CDG_HEIGHT * 4` bytes).
    pub fn render_rgba(&self, out: &mut [u8]) {
        for (i, &color_idx) in self.pixels.iter().enumerate() {
            let rgba = self.palette[(color_idx & 0x0F) as usize];
            let base = i * 4;
            if base + 4 <= out.len() {
                out[base..base + 4].copy_from_slice(&rgba);
            }
        }
    }

    fn process_pack(&mut self, pack: &[u8]) {
        let instruction = pack[1] & CDG_COMMAND_MASK;
        let data = &pack[4..20];
        match instruction {
            // Memory Preset
            1 => {
                let color = data[0] & 0x0F;
                let repeat = data[1] & 0x0F;
                if repeat == 0 {
                    self.pixels.fill(color);
                    self.dirty = true;
                }
            }
            // Border Preset
            2 => {
                self.border_color = data[0] & 0x0F;
                self.dirty = true;
            }
            // Tile Block (Normal = 6, XOR = 38)
            6 | 38 => {
                let xor_mode = instruction == 38;
                let color0 = data[0] & 0x0F;
                let color1 = data[1] & 0x0F;
                let row = (data[2] & 0x1F) as usize;
                let col = (data[3] & 0x3F) as usize;
                if row < 18 && col < 50 {
                    for y in 0..TILE_HEIGHT {
                        let line = data[4 + y] & 0x3F;
                        let py = row * TILE_HEIGHT + y;
                        for x in 0..TILE_WIDTH {
                            let px = col * TILE_WIDTH + x;
                            let bit = (line >> (5 - x)) & 1;
                            let c = if bit == 0 { color0 } else { color1 };
                            let idx = py * CDG_WIDTH + px;
                            if xor_mode {
                                self.pixels[idx] ^= c;
                            } else {
                                self.pixels[idx] = c;
                            }
                        }
                    }
                    self.dirty = true;
                }
            }
            // Load Color Table Low (0..7) or High (8..15)
            30 | 31 => {
                let offset = if instruction == 30 { 0 } else { 8 };
                for i in 0..8 {
                    let hi = data[i * 2] & 0x3F;
                    let lo = data[i * 2 + 1] & 0x3F;
                    let r = ((hi >> 2) & 0x0F) * 17;
                    let g = (((hi & 0x03) << 2) | ((lo >> 4) & 0x03)) * 17;
                    let b = (lo & 0x0F) * 17;
                    self.palette[offset + i] = [r, g, b, 255];
                }
                self.dirty = true;
            }
            // Scroll Preset / Scroll Copy
            20 | 24 => {
                self.h_offset = data[1] & 0x07;
                self.v_offset = data[2] & 0x0F;
                self.dirty = true;
            }
            _ => {}
        }
    }
}
