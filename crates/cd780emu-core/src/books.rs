//! Rainbow Book classification (Red, Yellow, Mixed-Mode, Orange) and Orange Book (CD-R/CD-RW)
//! ATIP metadata, staging items, and live burn progress types.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Standard Orange Book disc capacities in 2352-byte sectors.
pub const CAPACITY_74MIN_SECTORS: i32 = 333_000; // ~650 MB data / 74 min audio
pub const CAPACITY_80MIN_SECTORS: i32 = 360_000; // ~700 MB data / 80 min audio

/// Rainbow Book classification for a loaded CD image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DiscBookType {
    #[default]
    RedBook,
    YellowBook,
    MixedMode,
    OrangeBook,
}

impl DiscBookType {
    pub fn badge(self) -> &'static str {
        match self {
            DiscBookType::RedBook => "RED BOOK",
            DiscBookType::YellowBook => "YELLOW BOOK",
            DiscBookType::MixedMode => "MIXED MODE",
            DiscBookType::OrangeBook => "ORANGE BOOK",
        }
    }
}

/// Physical media kind for Orange Book writable discs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrangeBookMediaType {
    CdR,
    CdRw,
}

impl OrangeBookMediaType {
    pub fn label(self) -> &'static str {
        match self {
            OrangeBookMediaType::CdR => "CD-R",
            OrangeBookMediaType::CdRw => "CD-RW",
        }
    }
}

/// Session/finalization state of an Orange Book disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrangeBookState {
    Blank,
    OpenSession,
    Finalized,
}

impl OrangeBookState {
    pub fn label(self) -> &'static str {
        match self {
            OrangeBookState::Blank => "BLANK",
            OrangeBookState::OpenSession => "OPEN SESSION",
            OrangeBookState::Finalized => "FINALIZED",
        }
    }
}

/// Write pacing mode for Orange Book burning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OrangeWriteMode {
    #[default]
    SimulatedBurnSpeed,
    UnthrottledStorage,
}

/// ATIP (Absolute Time in Pregroove) metadata for Orange Book CD-R / CD-RW media.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtipMetadata {
    pub media_type: OrangeBookMediaType,
    pub state: OrangeBookState,
    pub capacity_sectors: i32,
    pub used_sectors: i32,
    pub rated_max_speed_x: u8,
    pub sessions_count: u8,
}

impl AtipMetadata {
    pub fn free_sectors(&self) -> i32 {
        (self.capacity_sectors - self.used_sectors).max(0)
    }

    pub fn free_mb(&self) -> f64 {
        (self.free_sectors() as f64 * 2048.0) / (1024.0 * 1024.0)
    }
}

/// An item staged for writing to an Orange Book disc.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StagedItem {
    DataFile {
        host_path: PathBuf,
        disc_name: String,
        size_bytes: u64,
    },
    EmptyDir {
        disc_path: String,
    },
    AudioTrack {
        host_path: PathBuf,
        title: String,
        sectors: i32,
    },
}

/// Live progress snapshot reported by the background Orange Book writer thread.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BurnProgress {
    pub active: bool,
    pub phase: String,
    pub written_sectors: i32,
    pub total_sectors: i32,
    pub buffer_fill: f32,
    pub last_error: Option<String>,
}
