//! Pure-Rust Easy CD Creator (.cif) and WinOnCD / Easy Media Creator (.c2d) readers.
//! Parses RIFF-chunked `.cif` ("RIFF....imag") and `.c2d` track/sector tables.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

struct ChunkSpan {
    start_lba: i32,
    sector_count: i32,
    file_offset: u64,
    sector_size: usize,
}

/// Disc image backed by Easy CD Creator `.cif` or WinOnCD `.c2d`.
pub struct CifC2dImage {
    toc: DiscToc,
    file: Mutex<File>,
    spans: Vec<ChunkSpan>,
}

impl CifC2dImage {
    /// Opens an Easy CD Creator `.cif` (RIFF "imag" container).
    pub fn open_cif(path: &Path) -> Result<Self, DriveError> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 12 {
            return Err(DriveError::Parse("CIF file too small".into()));
        }

        let mut hdr = [0u8; 12];
        file.read_exact(&mut hdr)?;
        if &hdr[0..4] != b"RIFF" || &hdr[8..12] != b"imag" {
            return Err(DriveError::Parse(
                "Invalid CIF header (expected RIFF....imag)".into(),
            ));
        }

        let mut spans = Vec::new();
        let mut tracks = Vec::new();
        let mut running_lba: i32 = 0;
        let mut track_num: u8 = 1;
        let mut pos: u64 = 12;

        while pos + 8 <= file_len {
            file.seek(SeekFrom::Start(pos))?;
            let mut chdr = [0u8; 8];
            if file.read_exact(&mut chdr).is_err() {
                break;
            }
            let tag = &chdr[0..4];
            let size = u32::from_le_bytes(chdr[4..8].try_into().unwrap()) as u64;
            let payload_pos = pos + 8;

            if tag == b"trck" || tag == b"data" {
                let mut meta = [0u8; 16];
                if size >= 16 && file.read_exact(&mut meta).is_ok() {
                    let sector_size = match u16::from_le_bytes([meta[4], meta[5]]) {
                        2048 => 2048,
                        2336 => 2336,
                        _ => RAW_SECTOR_BYTES,
                    };
                    let data_start = payload_pos + 16;
                    let data_len = size.saturating_sub(16);
                    let sectors = (data_len / sector_size as u64) as i32;
                    if sectors > 0 {
                        let start_lba = running_lba;
                        let end_lba = running_lba + sectors;
                        spans.push(ChunkSpan {
                            start_lba,
                            sector_count: sectors,
                            file_offset: data_start,
                            sector_size,
                        });
                        tracks.push(TrackEntry {
                            number: track_num,
                            mode: if sector_size == 2048 {
                                TrackMode::Mode1_2048
                            } else {
                                TrackMode::Audio
                            },
                            flags: TrackFlags::default(),
                            start_lba,
                            pregap_lba: None,
                            end_lba,
                            indices: vec![IndexPoint {
                                index: 1,
                                lba: start_lba,
                            }],
                            isrc: None,
                            title: None,
                            performer: None,
                        });
                        running_lba = end_lba;
                        track_num += 1;
                    }
                }
            }

            // RIFF chunks are word-aligned.
            pos = payload_pos + ((size + 1) & !1);
        }

        if tracks.is_empty() {
            // Fallback: treat payload after RIFF header as single raw stream.
            let sectors = ((file_len.saturating_sub(12)) / RAW_SECTOR_BYTES as u64) as i32;
            spans.push(ChunkSpan {
                start_lba: 0,
                sector_count: sectors,
                file_offset: 12,
                sector_size: RAW_SECTOR_BYTES,
            });
            tracks.push(TrackEntry {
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
            });
            running_lba = sectors;
        }

        let toc = DiscToc {
            format_name: "Easy CD Creator (.cif)".to_string(),
            completeness: Some(ArchivalCompleteness::PartialMetadataSynthesizedSub),
            mcn: None,
            title: None,
            performer: None,
            total_sectors: running_lba,
            lead_out_lba: running_lba,
            tracks,
            has_htoa: false,
            ..Default::default()
        };

        Ok(Self {
            toc,
            file: Mutex::new(file),
            spans,
        })
    }

    /// Opens a WinOnCD / Easy Media Creator `.c2d` image.
    pub fn open_c2d(path: &Path) -> Result<Self, DriveError> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 128 {
            return Err(DriveError::Parse("C2D file too small".into()));
        }

        let mut hdr = [0u8; 128];
        file.read_exact(&mut hdr)?;
        let sig_ok = hdr.starts_with(b"Adaptec CeQuadrat VirtualCD")
            || hdr.starts_with(b"Roxio")
            || hdr.starts_with(b"CeQuadrat");
        if !sig_ok {
            return Err(DriveError::Parse(
                "Unrecognized WinOnCD .c2d header signature".into(),
            ));
        }

        // WinOnCD .c2d stores header length / data start offset at 0x24 (u32 LE) or 0x800.
        let data_offset = u32::from_le_bytes(hdr[0x24..0x28].try_into().unwrap()) as u64;
        let start_off = if data_offset >= 128 && data_offset < file_len {
            data_offset
        } else {
            2048
        };

        let sectors = ((file_len.saturating_sub(start_off)) / RAW_SECTOR_BYTES as u64) as i32;
        let spans = vec![ChunkSpan {
            start_lba: 0,
            sector_count: sectors,
            file_offset: start_off,
            sector_size: RAW_SECTOR_BYTES,
        }];
        let tracks = vec![TrackEntry {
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
        }];

        let toc = DiscToc {
            format_name: "WinOnCD / Easy Media Creator (.c2d)".to_string(),
            completeness: Some(ArchivalCompleteness::PartialMetadataSynthesizedSub),
            mcn: None,
            title: None,
            performer: None,
            total_sectors: sectors,
            lead_out_lba: sectors,
            tracks,
            has_htoa: false,
            ..Default::default()
        };

        Ok(Self {
            toc,
            file: Mutex::new(file),
            spans,
        })
    }
}

impl DiscImage for CifC2dImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        for span in &self.spans {
            if lba >= span.start_lba && lba < span.start_lba + span.sector_count {
                let rel = (lba - span.start_lba) as u64;
                let off = span.file_offset + rel * span.sector_size as u64;
                let mut f = self.file.lock().unwrap();
                f.seek(SeekFrom::Start(off))?;
                let main_len = span.sector_size.min(RAW_SECTOR_BYTES);
                out.fill(0);
                f.read_exact(&mut out[..main_len])?;
                return Ok(());
            }
        }
        Err(DriveError::OutOfRange(lba))
    }

    fn read_subchannel(&self, _lba: i32, _out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        Ok(false)
    }
}
