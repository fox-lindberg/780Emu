//! Table of Contents (TOC), track modes, index points, and disc metadata types.
//! Used by both image readers and the drive simulator (including Hotswap TOC preservation).

use crate::books::{AtipMetadata, DiscBookType};
use crate::msf::Msf;
use serde::{Deserialize, Serialize};

/// Classification of a CD track's sector format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrackMode {
    Audio,
    Mode1_2048,
    Mode1_2352,
    Mode2_2336,
    Mode2_2352,
    Mode2Form1,
    Mode2Form2,
    Cdi2352,
}

impl TrackMode {
    /// Returns true if this track contains Redbook CD-DA audio rather than data.
    pub fn is_audio(self) -> bool {
        matches!(self, TrackMode::Audio)
    }

    /// Returns a short display label for the UI TOC table.
    pub fn short_label(self) -> &'static str {
        match self {
            TrackMode::Audio => "AUDIO",
            TrackMode::Mode1_2048 => "MODE1/2048",
            TrackMode::Mode1_2352 => "MODE1/2352",
            TrackMode::Mode2_2336 => "MODE2/2336",
            TrackMode::Mode2_2352 => "MODE2/2352",
            TrackMode::Mode2Form1 => "MODE2/F1",
            TrackMode::Mode2Form2 => "MODE2/F2",
            TrackMode::Cdi2352 => "CDI/2352",
        }
    }
}

/// An index marker within a track (e.g. Index 00 = pregap, Index 01 = track start).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexPoint {
    pub index: u8,
    pub lba: i32,
}

/// Control flags stored in Q-subchannel and CUE sheets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackFlags {
    pub pre_emphasis: bool,
    pub digital_copy_permitted: bool,
    pub four_channel: bool,
}

/// Metadata for a single track in the disc's Table of Contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackEntry {
    pub number: u8,
    pub mode: TrackMode,
    pub flags: TrackFlags,
    /// LBA of Index 01 (main track start).
    pub start_lba: i32,
    /// LBA of Index 00 (pregap start), if present before `start_lba`.
    pub pregap_lba: Option<i32>,
    /// Inclusive end LBA + 1 (exclusive upper bound).
    pub end_lba: i32,
    pub indices: Vec<IndexPoint>,
    pub isrc: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
}

impl TrackEntry {
    /// Returns the starting LBA including pregap (Index 00) if present.
    pub fn first_lba(&self) -> i32 {
        self.pregap_lba.unwrap_or(self.start_lba)
    }

    /// Returns the duration of the track from Index 01 to `end_lba` as MSF.
    pub fn duration_msf(&self) -> Msf {
        Msf::from_frames((self.end_lba - self.start_lba).max(0))
    }
}

/// Whether the loaded source provides real raw P-W subchannels or only partial metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchivalCompleteness {
    FullArchivalWithSubchannel,
    PartialMetadataSynthesizedSub,
}

/// Complete Table of Contents and disc-level metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscToc {
    pub format_name: String,
    pub completeness: Option<ArchivalCompleteness>,
    pub mcn: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub total_sectors: i32,
    pub lead_out_lba: i32,
    pub tracks: Vec<TrackEntry>,
    pub has_htoa: bool,
    pub book_type: DiscBookType,
    pub atip: Option<AtipMetadata>,
}

impl DiscToc {
    /// Classifies the disc as Red Book, Yellow Book, Mixed-Mode, or Orange Book.
    pub fn classify_book(&self) -> DiscBookType {
        if self.atip.is_some() {
            return DiscBookType::OrangeBook;
        }
        let has_audio = self.tracks.iter().any(|t| t.mode.is_audio());
        let has_data = self.tracks.iter().any(|t| !t.mode.is_audio());
        match (has_audio, has_data) {
            (true, true) => DiscBookType::MixedMode,
            (false, true) => DiscBookType::YellowBook,
            _ => DiscBookType::RedBook,
        }
    }

    /// Finds the track containing `lba` (checking Index 00 pregaps as well as Index 01..end).
    pub fn track_at_lba(&self, lba: i32) -> Option<&TrackEntry> {
        self.tracks
            .iter()
            .find(|t| lba >= t.first_lba() && lba < t.end_lba)
    }

    /// Returns track by 1-based track number.
    pub fn track_by_number(&self, num: u8) -> Option<&TrackEntry> {
        self.tracks.iter().find(|t| t.number == num)
    }

    /// Computes relative track/index and signed relative frame offset for a given LBA.
    /// Negative frame offset indicates we are inside Index 00 (pregap / HTOA countdown).
    pub fn locate_lba(&self, lba: i32) -> (u8, u8, i32) {
        if let Some(track) = self.track_at_lba(lba) {
            if lba < track.start_lba {
                // Inside Index 00 pregap: countdown to Index 01.
                return (track.number, 0, lba - track.start_lba);
            }
            let mut active_idx = 1u8;
            for idx in &track.indices {
                if idx.index >= 1 && lba >= idx.lba {
                    active_idx = idx.index;
                }
            }
            return (track.number, active_idx, lba - track.start_lba);
        }
        if lba < 0 {
            return (0, 0, lba);
        }
        (0xAA, 1, 0)
    }
}
