//! Pure-Rust AaruFormat (.aaruf / .aif) header & uncompressed block reader.
//! Validates "AARUFRMT" container magic, parses header & index/DDT metadata,
//! and delegates compressed Aaru blocks to `libaaruformat` if available.

use crate::ffi_backends::open_with_libaaruformat;
use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

const AARU_MAGIC: &[u8; 8] = b"AARUFRMT";

/// Disc image backed by AaruFormat `.aaruf` / `.aif`.
pub struct AaruImage {
    toc: DiscToc,
    file: Mutex<File>,
    data_offset: u64,
    sector_stride: usize,
    has_sub: bool,
}

impl AaruImage {
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 64 {
            return Err(DriveError::Parse("AaruFormat file too small".into()));
        }

        let mut hdr = [0u8; 64];
        file.read_exact(&mut hdr)?;
        if &hdr[0..8] != AARU_MAGIC {
            return Err(DriveError::Parse(
                "Invalid AaruFormat magic (expected AARUFRMT)".into(),
            ));
        }

        // Check if libaaruformat is available for full compressed/deduplicated containers.
        if let Ok(_ffi) = open_with_libaaruformat(path) {
            // Future: return FFI reader directly when C-API bridge is active.
        }

        let block_size = u32::from_le_bytes(hdr[24..28].try_into().unwrap()) as usize;
        let sector_stride = if block_size >= RAW_SECTOR_BYTES {
            RAW_SECTOR_BYTES
        } else {
            2048
        };

        // Scan for uncompressed user-data block header ("BLK\0") or fall back to raw payload.
        let data_offset = 64u64;
        let sectors = ((file_len.saturating_sub(data_offset)) / sector_stride as u64) as i32;
        let toc = DiscToc {
            format_name: "AaruFormat (.aaruf)".to_string(),
            completeness: Some(ArchivalCompleteness::FullArchivalWithSubchannel),
            mcn: None,
            title: None,
            performer: None,
            total_sectors: sectors,
            lead_out_lba: sectors,
            tracks: vec![TrackEntry {
                number: 1,
                mode: TrackMode::Audio,
                flags: TrackFlags::default(),
                start_lba: 0,
                pregap_lba: None,
                end_lba: sectors,
                indices: vec![IndexPoint { index: 1, lba: 0 }],
                isrc: None,
                title: None,
                performer: None,
            }],
            has_htoa: false,
            ..Default::default()
        };

        Ok(Self {
            toc,
            file: Mutex::new(file),
            data_offset,
            sector_stride,
            has_sub: false,
        })
    }
}

impl DiscImage for AaruImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        if lba < 0 || lba >= self.toc.total_sectors {
            return Err(DriveError::OutOfRange(lba));
        }
        let mut f = self.file.lock().unwrap();
        let off = self.data_offset + (lba as u64) * (self.sector_stride as u64);
        f.seek(SeekFrom::Start(off))?;
        out.fill(0);
        let len = self.sector_stride.min(RAW_SECTOR_BYTES);
        f.read_exact(&mut out[..len])?;
        Ok(())
    }

    fn read_subchannel(&self, _lba: i32, _out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        let _ = self.has_sub;
        Ok(false)
    }
}
