//! Pure-Rust Alcohol 120% (.mds / .mdf / .mdx) full-archival disc image reader.
//! Parses the "MEDIA DESCRIPTOR" binary header, session blocks, track blocks (including
//! pregap/extra blocks), and 2352-byte main + optional 96-byte P–W subchannels.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

const MDS_MAGIC: &[u8; 16] = b"MEDIA DESCRIPTOR";

struct MdsSpan {
    start_lba: i32,
    sector_count: i32,
    file_offset: u64,
    sector_size: usize,
    has_sub: bool,
}

/// Disc image backed by Alcohol 120% `.mds` + `.mdf` (or single-file `.mdx`).
pub struct MdsImage {
    toc: DiscToc,
    data_file: Mutex<File>,
    spans: Vec<MdsSpan>,
}

impl MdsImage {
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let mut raw = std::fs::read(path)?;
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        // Determine data file (.mdf for .mds, or self for .mdx).
        let data_path = if ext == "mdx" {
            path.to_path_buf()
        } else {
            let mdf = path.with_extension("mdf");
            if mdf.exists() {
                mdf
            } else {
                path.with_extension("MDF")
            }
        };

        // For .mdx, the MEDIA DESCRIPTOR footer is at the end (last u64 or magic scan).
        if ext == "mdx" && !raw.starts_with(MDS_MAGIC) {
            if let Some(pos) = raw.windows(MDS_MAGIC.len()).rposition(|w| w == MDS_MAGIC) {
                raw = raw[pos..].to_vec();
            }
        }

        if raw.len() < 0x5C || &raw[0..16] != MDS_MAGIC {
            return Err(DriveError::Parse("Invalid MDS/MDX magic header".into()));
        }

        let num_sessions = read_u16_le(&raw, 0x16)? as usize;
        let sessions_off = read_u32_le(&raw, 0x50)? as usize;

        let mut spans = Vec::new();
        let mut tracks = Vec::new();
        let mut any_sub = false;
        let mut running_lba: i32 = 0;

        for s in 0..num_sessions {
            let s_off = sessions_off + s * 24;
            if s_off + 24 > raw.len() {
                break;
            }
            let num_all_blocks = raw[s_off + 10] as usize;
            let tracks_off = read_u32_le(&raw, s_off + 20)? as usize;

            for b in 0..num_all_blocks {
                let t_off = tracks_off + b * 80;
                if t_off + 80 > raw.len() {
                    break;
                }
                let mode_byte = raw[t_off];
                let sub_mode = raw[t_off + 1];
                let flags_byte = raw[t_off + 2];
                let point = raw[t_off + 4];
                // Points 0xA0, 0xA1, 0xA2, 0xB0.. are lead-in/lead-out descriptors.
                if !(1..=99).contains(&point) {
                    continue;
                }

                let pmin = raw[t_off + 9];
                let psec = raw[t_off + 10];
                let pframe = raw[t_off + 11];
                let extra_off = read_u32_le(&raw, t_off + 12)? as usize;
                let sector_size = read_u16_le(&raw, t_off + 16)? as usize;
                let start_lba_val = read_i32_le(&raw, t_off + 36)?;
                let start_offset = read_u64_le(&raw, t_off + 40)?;

                let (pregap, track_sectors) = if extra_off > 0 && extra_off + 8 <= raw.len() {
                    let pg = read_u32_le(&raw, extra_off)?;
                    let ts = read_u32_le(&raw, extra_off + 4)?;
                    (
                        i32::try_from(pg).unwrap_or(0),
                        i32::try_from(ts).unwrap_or(0),
                    )
                } else {
                    let _ = (pmin, psec, pframe);
                    (0, 0)
                };

                let stride = if (2048..=2448).contains(&sector_size) {
                    sector_size
                } else {
                    RAW_SECTOR_BYTES
                };
                let has_sub = sub_mode != 0 && stride >= 2448;
                any_sub |= has_sub;

                // In MDS, `start_lba_val` is the track's Index 01 LBA and `track_sectors` is its span in .mdf.
                let track_start_lba = start_lba_val.max(running_lba);
                let pregap_lba = if pregap > 0 && track_start_lba >= pregap {
                    Some(track_start_lba - pregap)
                } else {
                    None
                };
                let end_lba = track_start_lba.saturating_add(track_sectors);

                spans.push(MdsSpan {
                    start_lba: track_start_lba,
                    sector_count: track_sectors,
                    file_offset: start_offset,
                    sector_size: stride,
                    has_sub,
                });

                let mode = mds_mode_to_track_mode(mode_byte, stride);
                let ctrl = flags_byte >> 4;
                let flags = TrackFlags {
                    pre_emphasis: (ctrl & 0x01) != 0 && mode.is_audio(),
                    digital_copy_permitted: (ctrl & 0x02) != 0,
                    four_channel: (ctrl & 0x08) != 0,
                };

                let mut indices = Vec::new();
                if let Some(p) = pregap_lba {
                    indices.push(IndexPoint { index: 0, lba: p });
                }
                indices.push(IndexPoint {
                    index: 1,
                    lba: track_start_lba,
                });

                tracks.push(TrackEntry {
                    number: point,
                    mode,
                    flags,
                    start_lba: track_start_lba,
                    pregap_lba,
                    end_lba,
                    indices,
                    isrc: None,
                    title: None,
                    performer: None,
                });

                running_lba = end_lba;
            }
        }

        if tracks.is_empty() {
            return Err(DriveError::Parse("No tracks found in .mds/.mdx".into()));
        }

        let data_file = File::open(&data_path)?;
        let toc = DiscToc {
            format_name: format!("Alcohol 120% (.{ext})"),
            completeness: Some(if any_sub {
                ArchivalCompleteness::FullArchivalWithSubchannel
            } else {
                ArchivalCompleteness::PartialMetadataSynthesizedSub
            }),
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
            data_file: Mutex::new(data_file),
            spans,
        })
    }
}

impl DiscImage for MdsImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        for span in &self.spans {
            if lba >= span.start_lba && lba < span.start_lba + span.sector_count {
                let rel = (lba - span.start_lba) as u64;
                let off = span.file_offset + rel * span.sector_size as u64;
                let mut f = self.data_file.lock().unwrap();
                f.seek(SeekFrom::Start(off))?;
                let main_len = span.sector_size.min(RAW_SECTOR_BYTES);
                out.fill(0);
                f.read_exact(&mut out[..main_len])?;
                return Ok(());
            }
        }
        Err(DriveError::OutOfRange(lba))
    }

    fn read_subchannel(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        for span in &self.spans {
            if span.has_sub && lba >= span.start_lba && lba < span.start_lba + span.sector_count {
                let rel = (lba - span.start_lba) as u64;
                let off = span.file_offset + rel * span.sector_size as u64 + RAW_SECTOR_BYTES as u64;
                let mut f = self.data_file.lock().unwrap();
                f.seek(SeekFrom::Start(off))?;
                f.read_exact(out)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn mds_mode_to_track_mode(mode_byte: u8, stride: usize) -> TrackMode {
    match mode_byte & 0x0F {
        0x09 => TrackMode::Audio,
        0x0A => {
            if stride >= 2352 {
                TrackMode::Mode1_2352
            } else {
                TrackMode::Mode1_2048
            }
        }
        0x0B..=0x0E => {
            if stride >= 2352 {
                TrackMode::Mode2_2352
            } else {
                TrackMode::Mode2_2336
            }
        }
        _ => TrackMode::Audio,
    }
}

fn read_u16_le(b: &[u8], off: usize) -> Result<u16, DriveError> {
    b.get(off..off + 2)
        .map(|s| u16::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| DriveError::Parse("Unexpected EOF in MDS".into()))
}

fn read_u32_le(b: &[u8], off: usize) -> Result<u32, DriveError> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| DriveError::Parse("Unexpected EOF in MDS".into()))
}

fn read_i32_le(b: &[u8], off: usize) -> Result<i32, DriveError> {
    b.get(off..off + 4)
        .map(|s| i32::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| DriveError::Parse("Unexpected EOF in MDS".into()))
}

fn read_u64_le(b: &[u8], off: usize) -> Result<u64, DriveError> {
    b.get(off..off + 8)
        .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| DriveError::Parse("Unexpected EOF in MDS".into()))
}
