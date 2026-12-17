//! CDRDAO (.toc / .bin) partial-metadata disc image reader.
//! Parses TRACK AUDIO/MODE1/MODE2, PREGAP, START, FILE/AUDIOFILE/DATAFILE declarations.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, Msf, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

struct TocSpan {
    file: Mutex<File>,
    start_lba: i32,
    sector_count: i32,
    file_byte_offset: u64,
}

/// Disc image backed by CDRDAO `.toc` + `.bin`.
pub struct TocBinImage {
    toc: DiscToc,
    spans: Vec<TocSpan>,
}

impl TocBinImage {
    pub fn open(toc_path: &Path) -> Result<Self, DriveError> {
        let content = std::fs::read_to_string(toc_path)?;
        let base_dir = toc_path.parent().unwrap_or_else(|| Path::new("."));

        struct RawTrack {
            mode: TrackMode,
            flags: TrackFlags,
            pregap_frames: i32,
            file_path: Option<PathBuf>,
            file_offset_frames: i32,
            length_frames: Option<i32>,
        }

        let mut raw_tracks: Vec<RawTrack> = Vec::new();
        let mut current: Option<RawTrack> = None;

        for raw_line in content.lines() {
            let line = raw_line.split("//").next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("TRACK ") {
                if let Some(t) = current.take() {
                    raw_tracks.push(t);
                }
                let mode_str = line[6..].trim().to_ascii_uppercase();
                let mode = match mode_str.as_str() {
                    "AUDIO" => TrackMode::Audio,
                    "MODE1" => TrackMode::Mode1_2048,
                    "MODE1_RAW" => TrackMode::Mode1_2352,
                    "MODE2" | "MODE2_FORM1" | "MODE2_FORM_MIX" => TrackMode::Mode2_2336,
                    "MODE2_RAW" => TrackMode::Mode2_2352,
                    _ => TrackMode::Audio,
                };
                current = Some(RawTrack {
                    mode,
                    flags: TrackFlags::default(),
                    pregap_frames: 0,
                    file_path: None,
                    file_offset_frames: 0,
                    length_frames: None,
                });
            } else if let Some(t) = current.as_mut() {
                if upper == "PRE_EMPHASIS" {
                    t.flags.pre_emphasis = true;
                } else if upper == "COPY" {
                    t.flags.digital_copy_permitted = true;
                } else if upper == "FOUR_CHANNEL_AUDIO" {
                    t.flags.four_channel = true;
                } else if upper.starts_with("PREGAP ") || upper.starts_with("SILENCE ") {
                    if let Some(msf) = line.split_whitespace().nth(1).and_then(Msf::parse) {
                        t.pregap_frames += msf.to_frames();
                    }
                } else if upper.starts_with("START ") {
                    if let Some(msf) = line.split_whitespace().nth(1).and_then(Msf::parse) {
                        t.pregap_frames = msf.to_frames();
                    }
                } else if upper.starts_with("FILE ")
                    || upper.starts_with("AUDIOFILE ")
                    || upper.starts_with("DATAFILE ")
                {
                    if let Some(first_q) = line.find('"') {
                        if let Some(end_q) = line[first_q + 1..].find('"') {
                            let fname = &line[first_q + 1..first_q + 1 + end_q];
                            t.file_path = Some(base_dir.join(fname));
                            let rest = line[first_q + 1 + end_q + 1..].trim();
                            let tokens: Vec<&str> = rest.split_whitespace().collect();
                            if let Some(off) = tokens.first().and_then(|s| Msf::parse(s)) {
                                t.file_offset_frames = off.to_frames();
                            }
                            if let Some(len) = tokens.get(1).and_then(|s| Msf::parse(s)) {
                                t.length_frames = Some(len.to_frames());
                            }
                        }
                    }
                }
            }
        }
        if let Some(t) = current.take() {
            raw_tracks.push(t);
        }

        if raw_tracks.is_empty() {
            return Err(DriveError::Parse("TOC file contains no TRACK entries".into()));
        }

        let mut spans = Vec::new();
        let mut tracks = Vec::new();
        let mut running_lba: i32 = 0;

        for (i, rt) in raw_tracks.iter().enumerate() {
            let path = rt
                .file_path
                .clone()
                .unwrap_or_else(|| toc_path.with_extension("bin"));
            let file = File::open(&path)?;
            let file_sectors = (file.metadata()?.len() / RAW_SECTOR_BYTES as u64) as i32;
            let count = rt
                .length_frames
                .unwrap_or((file_sectors - rt.file_offset_frames).max(0));

            let pregap_lba = if rt.pregap_frames > 0 {
                Some(running_lba)
            } else {
                None
            };
            let start_lba = running_lba + rt.pregap_frames;
            let end_lba = running_lba + count;

            spans.push(TocSpan {
                file: Mutex::new(file),
                start_lba: running_lba,
                sector_count: count,
                file_byte_offset: (rt.file_offset_frames as u64) * (RAW_SECTOR_BYTES as u64),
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
                number: (i + 1) as u8,
                mode: rt.mode,
                flags: rt.flags,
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

        let toc = DiscToc {
            format_name: "CDRDAO (TOC/BIN)".to_string(),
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

        Ok(Self { toc, spans })
    }
}

impl DiscImage for TocBinImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        for span in &self.spans {
            if lba >= span.start_lba && lba < span.start_lba + span.sector_count {
                let rel = (lba - span.start_lba) as u64;
                let offset = span.file_byte_offset + rel * RAW_SECTOR_BYTES as u64;
                let mut file = span.file.lock().unwrap();
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(out)?;
                return Ok(());
            }
        }
        Err(DriveError::OutOfRange(lba))
    }

    fn read_subchannel(&self, _lba: i32, _out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        Ok(false)
    }
}
