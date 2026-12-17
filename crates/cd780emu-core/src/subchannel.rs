//! Redbook P–W subchannel deinterleaving, Q-channel decoding, CRC-16 verification,
//! and Q-channel synthesis for partial-metadata disc formats (CUE/TOC/NRG/CDI/etc.).

use crate::msf::{Msf, SUBCHANNEL_BYTES};
use crate::toc::DiscToc;
use serde::{Deserialize, Serialize};

/// Decoded Q-subchannel payload (Mode 1 position data + control nibble).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubchannelQ {
    pub control: u8,
    pub adr: u8,
    pub track: u8,
    pub index: u8,
    pub rel_msf: Msf,
    pub abs_msf: Msf,
    pub crc_valid: bool,
    pub raw: [u8; 12],
}

impl SubchannelQ {
    /// Returns true if the Q-subchannel control bit 0 indicates 50/15 µs pre-emphasis.
    pub fn pre_emphasis(&self) -> bool {
        (self.control & 0x01) != 0 && !self.is_data()
    }

    /// Returns true if the Q-subchannel control bit 2 indicates a data track.
    pub fn is_data(&self) -> bool {
        (self.control & 0x04) != 0
    }

    /// Returns true if copy permitted bit (bit 1) is set.
    pub fn copy_permitted(&self) -> bool {
        (self.control & 0x02) != 0
    }
}

/// Deinterleaves 96 bytes of raw P–W subchannel data into 8 separate 12-byte channels.
/// Channel 0 = P, Channel 1 = Q, Channels 2..7 = R..W.
pub fn deinterleave_pw(raw_sub: &[u8; SUBCHANNEL_BYTES]) -> [[u8; 12]; 8] {
    let mut channels = [[0u8; 12]; 8];
    for (byte_idx, &b) in raw_sub.iter().enumerate() {
        let out_byte = byte_idx / 8;
        let out_bit = 7 - (byte_idx % 8);
        for ch in 0..8 {
            let bit = (b >> (7 - ch)) & 1;
            channels[ch][out_byte] |= bit << out_bit;
        }
    }
    channels
}

/// Decodes a 12-byte Q-subchannel buffer (BCD track/index/MSF + CRC-16 check).
pub fn decode_q_channel(q: &[u8; 12]) -> SubchannelQ {
    let control = (q[0] >> 4) & 0x0F;
    let adr = q[0] & 0x0F;
    let track = bcd_to_u8(q[1]);
    let index = bcd_to_u8(q[2]);
    let rel_msf = Msf::new(bcd_to_u8(q[3]), bcd_to_u8(q[4]), bcd_to_u8(q[5]));
    let abs_msf = Msf::new(bcd_to_u8(q[7]), bcd_to_u8(q[8]), bcd_to_u8(q[9]));

    // Redbook Q-channel CRC-16-CCITT (inverted in stored bytes 10..11).
    let computed = crc16_ccitt(&q[0..10]) ^ 0xFFFF;
    let stored = u16::from_be_bytes([q[10], q[11]]);

    SubchannelQ {
        control,
        adr,
        track,
        index,
        rel_msf,
        abs_msf,
        crc_valid: computed == stored,
        raw: *q,
    }
}

/// Synthesizes a valid Mode-1 Q-subchannel packet from a `DiscToc` and LBA
/// when reading partial-metadata formats that lack a raw `.sub` stream.
pub fn synthesize_q_channel(toc: &DiscToc, lba: i32) -> SubchannelQ {
    let (track_num, index, rel_frames) = toc.locate_lba(lba);
    let track_entry = toc.track_by_number(track_num);

    let mut control = 0u8;
    if let Some(t) = track_entry {
        if !t.mode.is_audio() {
            control |= 0x04;
        }
        if t.flags.pre_emphasis && t.mode.is_audio() {
            control |= 0x01;
        }
        if t.flags.digital_copy_permitted {
            control |= 0x02;
        }
        if t.flags.four_channel {
            control |= 0x08;
        }
    }

    let rel_msf = Msf::from_frames(rel_frames.abs());
    let abs_msf = Msf::from_lba(lba);

    let mut raw = [0u8; 12];
    raw[0] = (control << 4) | 0x01;
    raw[1] = u8_to_bcd(track_num);
    raw[2] = u8_to_bcd(index);
    raw[3] = u8_to_bcd(rel_msf.minute);
    raw[4] = u8_to_bcd(rel_msf.second);
    raw[5] = u8_to_bcd(rel_msf.frame);
    raw[6] = 0;
    raw[7] = u8_to_bcd(abs_msf.minute);
    raw[8] = u8_to_bcd(abs_msf.second);
    raw[9] = u8_to_bcd(abs_msf.frame);
    let crc = crc16_ccitt(&raw[0..10]) ^ 0xFFFF;
    raw[10] = (crc >> 8) as u8;
    raw[11] = (crc & 0xFF) as u8;

    SubchannelQ {
        control,
        adr: 1,
        track: track_num,
        index,
        rel_msf,
        abs_msf,
        crc_valid: true,
        raw,
    }
}

fn bcd_to_u8(b: u8) -> u8 {
    ((b >> 4) * 10) + (b & 0x0F)
}

fn u8_to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}
