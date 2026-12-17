//! Pure-Rust DiscJuggler (.cdi) disc image reader.
//! Parses v2 (0x80000004), v3 (0x80000005), and v3.5 (0x80000006) footer descriptors.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

const CDI_V2: u32 = 0x8000_0004;
const CDI_V3: u32 = 0x8000_0005;
const CDI_V35: u32 = 0x8000_0006;

const TRACK_START_MARKER: [u8; 10] = [0, 0, 1, 0, 0, 0, 255, 255, 255, 255];

struct CdiSpan {
    start_lba: i32,
    sector_count: i32,
    file_offset: u64,
    sector_size: usize,
}

/// Disc image backed by a Padus DiscJuggler `.cdi` file.
pub struct CdiImage {
    toc: DiscToc,
    file: Mutex<File>,
    spans: Vec<CdiSpan>,
}

impl CdiImage {
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 16 {
            return Err(DriveError::Parse("CDI file too small".into()));
        }

        let mut tail = [0u8; 8];
        file.seek(SeekFrom::Start(file_len - 8))?;
        file.read_exact(&mut tail)?;

        let version = u32::from_le_bytes(tail[0..4].try_into().unwrap());
        let header_val = u32::from_le_bytes(tail[4..8].try_into().unwrap()) as u64;

        let toc_offset = match version {
            CDI_V2 | CDI_V3 => header_val,
            CDI_V35 => file_len.saturating_sub(header_val),
            _ => {
                return Err(DriveError::Parse(format!(
                    "Unrecognized CDI version signature: 0x{version:08X}"
                )));
            }
        };

        if toc_offset >= file_len {
            return Err(DriveError::Parse("Invalid CDI TOC offset".into()));
        }

        file.seek(SeekFrom::Start(toc_offset))?;
        let mut toc_buf = Vec::new();
        file.read_to_end(&mut toc_buf)?;

        let mut cur = Cursor::new(&toc_buf);
        let num_sessions = read_u16_le(&mut cur)? as usize;

        let mut spans = Vec::new();
        let mut tracks = Vec::new();
        let mut running_lba: i32 = 0;
        let mut data_offset: u64 = 0;
        let mut track_num: u8 = 1;

        for _sess in 0..num_sessions {
            let num_tracks = read_u16_le(&mut cur)? as usize;
            for _trk in 0..num_tracks {
                // Seek to the 10-byte track start marker pattern (00 00 01 00 00 00 FF FF FF FF)
                if !advance_to_marker(&mut cur, &TRACK_START_MARKER) {
                    break;
                }
                // Skip second copy of 10-byte marker + 4 padding bytes
                let _ = skip_bytes(&mut cur, 14);
                let fname_len = read_u8(&mut cur).unwrap_or(0) as usize;
                let _ = skip_bytes(&mut cur, fname_len + 11 + 4 + 4 + 8);
                let pregap_len = read_u32_le(&mut cur).unwrap_or(0) as i32;
                let track_len = read_u32_le(&mut cur).unwrap_or(0) as i32;
                let _ = skip_bytes(&mut cur, 6);
                let mode_val = read_u32_le(&mut cur).unwrap_or(0);
                let _ = skip_bytes(&mut cur, 12);
                let _start_lba_hint = read_u32_le(&mut cur).unwrap_or(0);
                let total_len = read_u32_le(&mut cur).unwrap_or(0) as i32;
                let _ = skip_bytes(&mut cur, 16);
                let sec_size_code = read_u32_le(&mut cur).unwrap_or(2);
                let _ = skip_bytes(&mut cur, 29);
                if version != CDI_V2 {
                    let _ = skip_bytes(&mut cur, 5);
                    let ext = read_u32_le(&mut cur).unwrap_or(0);
                    if ext == 0xFFFF_FFFF {
                        let _ = skip_bytes(&mut cur, 78);
                    }
                }

                let sector_size = match sec_size_code {
                    0 => 2048,
                    1 => 2336,
                    2 => 2352,
                    3 => 2448,
                    _ => 2352,
                };
                let mode = match mode_val {
                    0 => TrackMode::Audio,
                    1 => {
                        if sector_size >= 2352 {
                            TrackMode::Mode1_2352
                        } else {
                            TrackMode::Mode1_2048
                        }
                    }
                    2 => {
                        if sector_size >= 2352 {
                            TrackMode::Mode2_2352
                        } else {
                            TrackMode::Mode2_2336
                        }
                    }
                    _ => TrackMode::Audio,
                };

                let count = total_len.max(pregap_len + track_len);
                let pregap_lba = if pregap_len > 0 {
                    Some(running_lba)
                } else {
                    None
                };
                let start_lba = running_lba + pregap_len;
                let end_lba = running_lba + count;

                spans.push(CdiSpan {
                    start_lba: running_lba,
                    sector_count: count,
                    file_offset: data_offset,
                    sector_size,
                });

                let mut indices = Vec::new();
                if let Some(p) = pregap_lba {
                    indices.push(IndexPoint { index: 0, lba: p });
                }
                indices.push(IndexPoint {
                    index: 1,
                    lba: start_lba,
                });

                tracks.push(TrackEntry {
                    number: track_num,
                    mode,
                    flags: TrackFlags::default(),
                    start_lba,
                    pregap_lba,
                    end_lba,
                    indices,
                    isrc: None,
                    title: None,
                    performer: None,
                });

                data_offset += (count as u64) * (sector_size as u64);
                running_lba = end_lba;
                track_num += 1;
            }
            // Session trailer
            let _ = skip_bytes(&mut cur, 12);
            if version != CDI_V2 {
                let _ = skip_bytes(&mut cur, 1);
            }
        }

        if tracks.is_empty() {
            return Err(DriveError::Parse("No tracks parsed from .cdi descriptor".into()));
        }

        let toc = DiscToc {
            format_name: "DiscJuggler (.cdi)".to_string(),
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
}

impl DiscImage for CdiImage {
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

fn read_u8(c: &mut Cursor<&Vec<u8>>) -> Result<u8, DriveError> {
    let mut b = [0u8; 1];
    c.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u16_le(c: &mut Cursor<&Vec<u8>>) -> Result<u16, DriveError> {
    let mut b = [0u8; 2];
    c.read_exact(&mut b)?;
    Ok(u16::from_le_bytes(b))
}

fn read_u32_le(c: &mut Cursor<&Vec<u8>>) -> Result<u32, DriveError> {
    let mut b = [0u8; 4];
    c.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn skip_bytes(c: &mut Cursor<&Vec<u8>>, n: usize) -> Result<(), DriveError> {
    c.seek(SeekFrom::Current(n as i64))?;
    Ok(())
}

fn advance_to_marker(c: &mut Cursor<&Vec<u8>>, marker: &[u8]) -> bool {
    let pos = c.position() as usize;
    let buf = c.get_ref();
    if let Some(found) = buf[pos..].windows(marker.len()).position(|w| w == marker) {
        c.set_position((pos + found + marker.len()) as u64);
        true
    } else {
        false
    }
}
