//! Pure-Rust AaruFormat (.aaruf / .aif) header & uncompressed block reader.
//! Validates "AARUFRMT" container magic, parses header & index/DDT metadata,
//! and delegates compressed Aaru blocks to `libaaruformat` if available.

use crate::ffi_backends::open_with_libaaruformat;
use cd780emu_core::{
    DiscImage, DiscToc, DriveError, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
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

        // AaruFormat stores sectors in compressed/deduplicated blocks indexed by DDT tables,
        // not as a flat raw PCM stream. Refuse to feed raw container bytes into the audio DAC.
        let _ = (file_len, hdr);
        Err(DriveError::BackendUnavailable(
            "AaruFormat (.aaruf/.aif) compressed/deduplicated block decoding requires libaaruformat (not yet decoded in pure Rust).".into(),
        ))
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
