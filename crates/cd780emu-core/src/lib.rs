//! `cd780emu-core` — Core Redbook CD-DA types, subchannel codecs, CD+G decoder, DSP, and drive simulator.

pub mod books;
pub mod cdg;
pub mod drive;
pub mod dsp;
pub mod msf;
pub mod subchannel;
pub mod toc;

pub use books::{
    AtipMetadata, BurnProgress, DiscBookType, OrangeBookMediaType, OrangeBookState,
    OrangeWriteMode, StagedItem, CAPACITY_74MIN_SECTORS, CAPACITY_80MIN_SECTORS,
};
pub use cdg::{CdgDecoder, CDG_HEIGHT, CDG_WIDTH};
pub use drive::{
    BufferMode, DeEmphasisMode, DiscImage, DriveError, DriveSettings, DriveSimulator, DriveState,
    DriveTelemetry, HighSpeedAudioMode, SectorHealth,
};
pub use msf::{Msf, RAW_SECTOR_BYTES, RAW_WITH_SUB_BYTES, REDBOOK_SAMPLE_RATE, SECTORS_PER_SECOND, SUBCHANNEL_BYTES};
pub use subchannel::{decode_q_channel, deinterleave_pw, synthesize_q_channel, SubchannelQ};
pub use toc::{ArchivalCompleteness, DiscToc, IndexPoint, TrackEntry, TrackFlags, TrackMode};
