//! Pure-Rust Nero Burning ROM (.nrg) disc image reader.
//! Supports NRG v1 ("NERO" + u32 offset) and NRG v2 ("NER5" + u64 offset) footers,
//! parsing DAOX/DAOI (Disc-at-Once) and ETN2/ETNF (Track-at-Once) chunk tables.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

struct NrgTrackSpan {
    start_lba: i32,
    sector_count: i32,
    file_offset: u64,
    sector_size: usize,
    has_sub: bool,
}

/// Disc image backed by a Nero `.nrg` file.
pub struct NrgImage {
    toc: DiscToc,
    file: Mutex<File>,
    spans: Vec<NrgTrackSpan>,
}

impl NrgImage {
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 12 {
            return Err(DriveError::Parse("NRG file too small".into()));
        }

        // Check NRG v2 ("NER5" at EOF - 12) then v1 ("NERO" at EOF - 8).
        let mut tail = [0u8; 12];
        file.seek(SeekFrom::Start(file_len - 12))?;
        file.read_exact(&mut tail)?;

        let chunk_offset: u64 = if &tail[0..4] == b"NER5" {
            u64::from_be_bytes(tail[4..12].try_into().unwrap())
        } else if &tail[4..8] == b"NERO" {
            u32::from_be_bytes(tail[8..12].try_into().unwrap()) as u64
        } else {
            return Err(DriveError::Parse(
                "Missing NERO/NER5 footer signature in .nrg".into(),
            ));
        };

        if chunk_offset >= file_len {
            return Err(DriveError::Parse("Invalid NRG footer offset".into()));
        }

        file.seek(SeekFrom::Start(chunk_offset))?;
        let mut footer_buf = Vec::new();
        file.read_to_end(&mut footer_buf)?;

        let mut spans = Vec::new();
        let mut tracks = Vec::new();
        let mut running_lba: i32 = 0;
        let mut mcn: Option<String> = None;
        let mut any_sub = false;

        let mut pos = 0usize;
        while pos + 8 <= footer_buf.len() {
            let tag = &footer_buf[pos..pos + 4];
            let size = u32::from_be_bytes(footer_buf[pos + 4..pos + 8].try_into().unwrap()) as usize;
            pos += 8;
            if pos + size > footer_buf.len() {
                break;
            }
            let payload = &footer_buf[pos..pos + size];
            pos += size;

            match tag {
                b"END!" => break,
                // DAOX: 64-bit Disc-at-Once track descriptors (header 22 bytes, 42 bytes per track)
                b"DAOX" if payload.len() >= 22 => {
                    if let Ok(cat) = std::str::from_utf8(&payload[4..17]) {
                        let trimmed = cat.trim_matches('\0').trim();
                        if !trimmed.is_empty() {
                            mcn = Some(trimmed.to_string());
                        }
                    }
                    let first_trk = payload[20];
                    let last_trk = payload[21];
                    let count = last_trk.saturating_sub(first_trk) as usize + 1;
                    for i in 0..count {
                        let base = 22 + i * 42;
                        if base + 42 > payload.len() {
                            break;
                        }
                        let sector_size =
                            u16::from_be_bytes([payload[base + 12], payload[base + 13]]) as usize;
                        let mode_byte = payload[base + 14];
                        let pregap_off =
                            u64::from_be_bytes(payload[base + 18..base + 26].try_into().unwrap());
                        let index1_off =
                            u64::from_be_bytes(payload[base + 26..base + 34].try_into().unwrap());
                        let end_off =
                            u64::from_be_bytes(payload[base + 34..base + 42].try_into().unwrap());

                        let stride = sector_size.max(2048);
                        let pregap_sectors =
                            (index1_off.saturating_sub(pregap_off) / stride as u64) as i32;
                        let total_sectors =
                            (end_off.saturating_sub(pregap_off) / stride as u64) as i32;
                        let has_sub = stride == 2448;
                        any_sub |= has_sub;

                        let pregap_lba = if pregap_sectors > 0 {
                            Some(running_lba)
                        } else {
                            None
                        };
                        let start_lba = running_lba + pregap_sectors;
                        let end_lba = running_lba + total_sectors;

                        spans.push(NrgTrackSpan {
                            start_lba: running_lba,
                            sector_count: total_sectors,
                            file_offset: pregap_off,
                            sector_size: stride,
                            has_sub,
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
                            number: first_trk + i as u8,
                            mode: nrg_mode_to_track_mode(mode_byte, stride),
                            flags: TrackFlags::default(),
                            start_lba,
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
                // DAOI: 32-bit Disc-at-Once track descriptors (header 22 bytes, 30 bytes per track)
                b"DAOI" if payload.len() >= 22 && tracks.is_empty() => {
                    let first_trk = payload[20];
                    let last_trk = payload[21];
                    let count = last_trk.saturating_sub(first_trk) as usize + 1;
                    for i in 0..count {
                        let base = 22 + i * 30;
                        if base + 30 > payload.len() {
                            break;
                        }
                        let sector_size =
                            u16::from_be_bytes([payload[base + 12], payload[base + 13]]) as usize;
                        let mode_byte = payload[base + 14];
                        let pregap_off =
                            u32::from_be_bytes(payload[base + 18..base + 22].try_into().unwrap())
                                as u64;
                        let index1_off =
                            u32::from_be_bytes(payload[base + 22..base + 26].try_into().unwrap())
                                as u64;
                        let end_off =
                            u32::from_be_bytes(payload[base + 26..base + 30].try_into().unwrap())
                                as u64;

                        let stride = sector_size.max(2048);
                        let pregap_sectors =
                            (index1_off.saturating_sub(pregap_off) / stride as u64) as i32;
                        let total_sectors =
                            (end_off.saturating_sub(pregap_off) / stride as u64) as i32;
                        let has_sub = stride == 2448;
                        any_sub |= has_sub;

                        let pregap_lba = if pregap_sectors > 0 {
                            Some(running_lba)
                        } else {
                            None
                        };
                        let start_lba = running_lba + pregap_sectors;
                        let end_lba = running_lba + total_sectors;

                        spans.push(NrgTrackSpan {
                            start_lba: running_lba,
                            sector_count: total_sectors,
                            file_offset: pregap_off,
                            sector_size: stride,
                            has_sub,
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
                            number: first_trk + i as u8,
                            mode: nrg_mode_to_track_mode(mode_byte, stride),
                            flags: TrackFlags::default(),
                            start_lba,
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
                // ETN2: 64-bit Track-at-Once (32 bytes per track)
                b"ETN2" if tracks.is_empty() => {
                    for (i, entry) in payload.chunks_exact(32).enumerate() {
                        let offset = u64::from_be_bytes(entry[0..8].try_into().unwrap());
                        let byte_len = u64::from_be_bytes(entry[8..16].try_into().unwrap());
                        let mode_byte = entry[19];
                        let stride = if mode_byte == 0x07 { 2352 } else { 2048 };
                        let sectors = (byte_len / stride as u64) as i32;
                        let start_lba = running_lba;
                        let end_lba = running_lba + sectors;

                        spans.push(NrgTrackSpan {
                            start_lba,
                            sector_count: sectors,
                            file_offset: offset,
                            sector_size: stride,
                            has_sub: false,
                        });
                        tracks.push(TrackEntry {
                            number: (i + 1) as u8,
                            mode: nrg_mode_to_track_mode(mode_byte, stride),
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
                    }
                }
                // ETNF: 32-bit Track-at-Once (20 bytes per track)
                b"ETNF" if tracks.is_empty() => {
                    for (i, entry) in payload.chunks_exact(20).enumerate() {
                        let offset = u32::from_be_bytes(entry[0..4].try_into().unwrap()) as u64;
                        let byte_len = u32::from_be_bytes(entry[4..8].try_into().unwrap()) as u64;
                        let mode_byte = entry[11];
                        let stride = if mode_byte == 0x07 { 2352 } else { 2048 };
                        let sectors = (byte_len / stride as u64) as i32;
                        let start_lba = running_lba;
                        let end_lba = running_lba + sectors;

                        spans.push(NrgTrackSpan {
                            start_lba,
                            sector_count: sectors,
                            file_offset: offset,
                            sector_size: stride,
                            has_sub: false,
                        });
                        tracks.push(TrackEntry {
                            number: (i + 1) as u8,
                            mode: nrg_mode_to_track_mode(mode_byte, stride),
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
                    }
                }
                _ => {}
            }
        }

        if tracks.is_empty() {
            return Err(DriveError::Parse("No tracks found in .nrg footer".into()));
        }

        let toc = DiscToc {
            format_name: "Nero Burning ROM (.nrg)".to_string(),
            completeness: Some(if any_sub {
                ArchivalCompleteness::FullArchivalWithSubchannel
            } else {
                ArchivalCompleteness::PartialMetadataSynthesizedSub
            }),
            mcn,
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

impl DiscImage for NrgImage {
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

    fn read_subchannel(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        for span in &self.spans {
            if span.has_sub && lba >= span.start_lba && lba < span.start_lba + span.sector_count {
                let rel = (lba - span.start_lba) as u64;
                let off = span.file_offset + rel * span.sector_size as u64 + RAW_SECTOR_BYTES as u64;
                let mut f = self.file.lock().unwrap();
                f.seek(SeekFrom::Start(off))?;
                f.read_exact(out)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn nrg_mode_to_track_mode(mode_byte: u8, sector_size: usize) -> TrackMode {
    match mode_byte {
        0x07 => TrackMode::Audio,
        0x00 | 0x05 => {
            if sector_size >= 2352 {
                TrackMode::Mode1_2352
            } else {
                TrackMode::Mode1_2048
            }
        }
        0x02 | 0x03 | 0x06 => {
            if sector_size >= 2352 {
                TrackMode::Mode2_2352
            } else {
                TrackMode::Mode2_2336
            }
        }
        _ => TrackMode::Audio,
    }
}
