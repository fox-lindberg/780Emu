//! MSF (Minute:Second:Frame) and LBA addressing utilities for Redbook CD-DA.
//! Handles standard 75-frames-per-second CD addressing and the 150-frame (2-second) lead-in offset.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Raw CD sector size in bytes (2352 bytes = 588 stereo 16-bit PCM samples).
pub const RAW_SECTOR_BYTES: usize = 2352;

/// Raw subchannel size per sector in bytes (P–W channels, 96 bytes).
pub const SUBCHANNEL_BYTES: usize = 96;

/// Combined raw sector + subchannel size (2448 bytes).
pub const RAW_WITH_SUB_BYTES: usize = RAW_SECTOR_BYTES + SUBCHANNEL_BYTES;

/// Standard Redbook CD-DA sample rate in Hz.
pub const REDBOOK_SAMPLE_RATE: u32 = 44_100;

/// Standard Redbook 1x sector rate (frames per second).
pub const SECTORS_PER_SECOND: u32 = 75;

/// Standard 2-second (150-frame) pregap offset between LBA 0 and absolute MSF 00:02:00.
pub const LEAD_IN_OFFSET_FRAMES: i32 = 150;

/// Represents a CD-ROM / Redbook Minute:Second:Frame address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Msf {
    pub minute: u8,
    pub second: u8,
    pub frame: u8,
}

impl Msf {
    /// Creates a new MSF address, clamping seconds to 0..59 and frames to 0..74.
    pub fn new(minute: u8, second: u8, frame: u8) -> Self {
        Self {
            minute,
            second: second.min(59),
            frame: frame.min(74),
        }
    }

    /// Converts a relative MSF (00:00:00 = 0 frames) to a frame count.
    pub fn to_frames(self) -> i32 {
        (self.minute as i32) * 60 * 75 + (self.second as i32) * 75 + (self.frame as i32)
    }

    /// Converts a frame count to relative MSF. Negative frame counts clamp to 00:00:00.
    pub fn from_frames(frames: i32) -> Self {
        let f = frames.max(0);
        let minute = (f / (60 * 75)) as u8;
        let rem = f % (60 * 75);
        let second = (rem / 75) as u8;
        let frame = (rem % 75) as u8;
        Self {
            minute,
            second,
            frame,
        }
    }

    /// Converts an LBA (where LBA 0 = absolute 00:02:00) to absolute disc MSF.
    pub fn from_lba(lba: i32) -> Self {
        Self::from_frames(lba + LEAD_IN_OFFSET_FRAMES)
    }

    /// Converts an absolute disc MSF to LBA (where 00:02:00 = LBA 0).
    pub fn to_lba(self) -> i32 {
        self.to_frames() - LEAD_IN_OFFSET_FRAMES
    }

    /// Parses "MM:SS:FF" string into an `Msf`.
    pub fn parse(s: &str) -> Option<Self> {
        let mut parts = s.trim().split(':');
        let m = parts.next()?.parse::<u8>().ok()?;
        let sec = parts.next()?.parse::<u8>().ok()?;
        let f = parts.next()?.parse::<u8>().ok()?;
        if parts.next().is_some() || sec >= 60 || f >= 75 {
            return None;
        }
        Some(Self {
            minute: m,
            second: sec,
            frame: f,
        })
    }
}

impl fmt::Display for Msf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.minute, self.second, self.frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msf_lba_roundtrip() {
        assert_eq!(Msf::from_lba(0), Msf::new(0, 2, 0));
        assert_eq!(Msf::new(0, 2, 0).to_lba(), 0);
        assert_eq!(Msf::from_lba(4500).to_lba(), 4500);
        assert_eq!(Msf::parse("12:34:56"), Some(Msf::new(12, 34, 56)));
    }
}
