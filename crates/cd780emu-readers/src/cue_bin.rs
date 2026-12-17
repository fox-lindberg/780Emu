//! Redumper (.bin/.cue/.sub) and CDRWIN (.cue/.bin) disc image reader.
//! Supports single-BIN and multi-BIN CUE sheets, INDEX 00/01+, PREGAP, FLAGS, CD-Text,
//! and optional companion `.sub` raw 96-byte P–W subchannel files.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, Msf, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

struct BinSpan {
    file: Mutex<File>,
    file_byte_offset: u64,
    start_lba: i32,
    sector_count: i32,
    sector_size: usize,
}

/// Disc image backed by CUE + BIN(s) and an optional `.sub` file.
pub struct CueBinImage {
    toc: DiscToc,
    spans: Vec<BinSpan>,
    sub_file: Option<Mutex<File>>,
}

impl CueBinImage {
    /// Opens a `.cue` file and resolves referenced `.bin` files and optional companion `.sub`.
    pub fn open(cue_path: &Path) -> Result<Self, DriveError> {
        let content = std::fs::read_to_string(cue_path)?;
        let base_dir = cue_path.parent().unwrap_or_else(|| Path::new("."));

        let mut disc_title: Option<String> = None;
        let mut disc_performer: Option<String> = None;
        let mut mcn: Option<String> = None;

        struct ParsedFile {
            path: PathBuf,
            tracks: Vec<ParsedTrack>,
        }
        struct ParsedTrack {
            number: u8,
            mode: TrackMode,
            flags: TrackFlags,
            pregap_frames: i32,
            indices: Vec<(u8, i32)>, // (index_num, file_relative_frames)
            isrc: Option<String>,
            title: Option<String>,
            performer: Option<String>,
        }

        let mut files: Vec<ParsedFile> = Vec::new();
        let mut current_track: Option<ParsedTrack> = None;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with("REM ") {
                continue;
            }
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("CATALOG ") {
                mcn = Some(unquote(line[8..].trim()));
            } else if upper.starts_with("TITLE ") {
                let val = unquote(line[6..].trim());
                if let Some(t) = current_track.as_mut() {
                    t.title = Some(val);
                } else {
                    disc_title = Some(val);
                }
            } else if upper.starts_with("PERFORMER ") {
                let val = unquote(line[10..].trim());
                if let Some(t) = current_track.as_mut() {
                    t.performer = Some(val);
                } else {
                    disc_performer = Some(val);
                }
            } else if upper.starts_with("FILE ") {
                if let Some(t) = current_track.take() {
                    if let Some(f) = files.last_mut() {
                        f.tracks.push(t);
                    }
                }
                let filename = extract_cue_filename(line)
                    .ok_or_else(|| DriveError::Parse(format!("Invalid FILE line: {line}")))?;
                files.push(ParsedFile {
                    path: base_dir.join(filename),
                    tracks: Vec::new(),
                });
            } else if upper.starts_with("TRACK ") {
                if let Some(t) = current_track.take() {
                    if let Some(f) = files.last_mut() {
                        f.tracks.push(t);
                    }
                }
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 3 {
                    return Err(DriveError::Parse(format!("Invalid TRACK line: {line}")));
                }
                let num = parts[1]
                    .parse::<u8>()
                    .map_err(|_| DriveError::Parse(format!("Invalid track number: {}", parts[1])))?;
                let mode = parse_cue_mode(parts[2]);
                current_track = Some(ParsedTrack {
                    number: num,
                    mode,
                    flags: TrackFlags::default(),
                    pregap_frames: 0,
                    indices: Vec::new(),
                    isrc: None,
                    title: None,
                    performer: None,
                });
            } else if let Some(t) = current_track.as_mut() {
                if upper.starts_with("FLAGS ") {
                    for tok in upper[6..].split_whitespace() {
                        match tok {
                            "PRE" => t.flags.pre_emphasis = true,
                            "DCP" => t.flags.digital_copy_permitted = true,
                            "4CH" => t.flags.four_channel = true,
                            _ => {}
                        }
                    }
                } else if upper.starts_with("ISRC ") {
                    t.isrc = Some(unquote(line[5..].trim()));
                } else if upper.starts_with("PREGAP ") {
                    if let Some(msf) = Msf::parse(&line[7..]) {
                        t.pregap_frames = msf.to_frames();
                    }
                } else if upper.starts_with("INDEX ") {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 3 {
                        let idx = parts[1].parse::<u8>().unwrap_or(1);
                        if let Some(msf) = Msf::parse(parts[2]) {
                            t.indices.push((idx, msf.to_frames()));
                        }
                    }
                }
            }
        }

        if let Some(t) = current_track.take() {
            if let Some(f) = files.last_mut() {
                f.tracks.push(t);
            }
        }

        if files.is_empty() {
            return Err(DriveError::Parse("CUE sheet contains no FILE entries".into()));
        }

        let mut spans = Vec::new();
        let mut tracks = Vec::new();
        let mut running_lba: i32 = 0;

        for pf in &files {
            let file = File::open(&pf.path)?;
            let file_len = file.metadata()?.len();
            let sector_size = pf
                .tracks
                .first()
                .map(|t| match t.mode {
                    TrackMode::Mode1_2048 => 2048,
                    TrackMode::Mode2_2336 => 2336,
                    _ => RAW_SECTOR_BYTES,
                })
                .unwrap_or(RAW_SECTOR_BYTES);
            let file_sectors = (file_len / sector_size as u64) as i32;
            let file_base_lba = running_lba;

            spans.push(BinSpan {
                file: Mutex::new(file),
                file_byte_offset: 0,
                start_lba: file_base_lba,
                sector_count: file_sectors,
                sector_size,
            });

            for (ti, pt) in pf.tracks.iter().enumerate() {
                let idx0_lba = pt
                    .indices
                    .iter()
                    .find(|(i, _)| *i == 0)
                    .map(|(_, f)| file_base_lba + *f);
                let idx1_lba = pt
                    .indices
                    .iter()
                    .find(|(i, _)| *i == 1)
                    .map(|(_, f)| file_base_lba + *f)
                    .unwrap_or(file_base_lba);

                let next_lba = if ti + 1 < pf.tracks.len() {
                    let next_t = &pf.tracks[ti + 1];
                    next_t
                        .indices
                        .first()
                        .map(|(_, f)| file_base_lba + *f)
                        .unwrap_or(file_base_lba + file_sectors)
                } else {
                    file_base_lba + file_sectors
                };

                let indices = pt
                    .indices
                    .iter()
                    .map(|(i, f)| IndexPoint {
                        index: *i,
                        lba: file_base_lba + *f,
                    })
                    .collect();

                tracks.push(TrackEntry {
                    number: pt.number,
                    mode: pt.mode,
                    flags: pt.flags,
                    start_lba: idx1_lba,
                    pregap_lba: idx0_lba,
                    end_lba: next_lba,
                    indices,
                    isrc: pt.isrc.clone(),
                    title: pt.title.clone(),
                    performer: pt.performer.clone(),
                });
            }

            running_lba += file_sectors;
        }

        // Check for companion `.sub` file (Redumper archival format).
        let sub_path = cue_path.with_extension("sub");
        let sub_file = if sub_path.exists() {
            Some(Mutex::new(File::open(&sub_path)?))
        } else {
            None
        };

        let has_htoa = tracks
            .first()
            .and_then(|t| t.pregap_lba.map(|p| p < t.start_lba))
            .unwrap_or(false);

        let completeness = if sub_file.is_some() {
            ArchivalCompleteness::FullArchivalWithSubchannel
        } else {
            ArchivalCompleteness::PartialMetadataSynthesizedSub
        };

        let format_name = if sub_file.is_some() {
            "Redumper (CUE/BIN/SUB)".to_string()
        } else {
            "CDRWIN (CUE/BIN)".to_string()
        };

        let toc = DiscToc {
            format_name,
            completeness: Some(completeness),
            mcn,
            title: disc_title,
            performer: disc_performer,
            total_sectors: running_lba,
            lead_out_lba: running_lba,
            tracks,
            has_htoa,
            ..Default::default()
        };

        Ok(Self {
            toc,
            spans,
            sub_file,
        })
    }
}

impl DiscImage for CueBinImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        for span in &self.spans {
            if lba >= span.start_lba && lba < span.start_lba + span.sector_count {
                let rel = (lba - span.start_lba) as u64;
                let offset = span.file_byte_offset + rel * span.sector_size as u64;
                let mut file = span.file.lock().unwrap();
                file.seek(SeekFrom::Start(offset))?;
                if span.sector_size == RAW_SECTOR_BYTES {
                    file.read_exact(out)?;
                } else {
                    out.fill(0);
                    let len = span.sector_size.min(RAW_SECTOR_BYTES);
                    file.read_exact(&mut out[..len])?;
                }
                return Ok(());
            }
        }
        Err(DriveError::OutOfRange(lba))
    }

    fn read_subchannel(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        let Some(sub_mutex) = &self.sub_file else {
            return Ok(false);
        };
        if lba < 0 || lba >= self.toc.total_sectors {
            return Ok(false);
        }
        let mut file = sub_mutex.lock().unwrap();
        let offset = (lba as u64) * (SUBCHANNEL_BYTES as u64);
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return Ok(false);
        }
        match file.read_exact(out) {
            Ok(()) => Ok(true),
            Err(_) => Ok(false),
        }
    }
}

fn unquote(s: &str) -> String {
    s.trim_matches('"').to_string()
}

fn extract_cue_filename(line: &str) -> Option<String> {
    if let Some(first_q) = line.find('"') {
        if let Some(last_q) = line[first_q + 1..].find('"') {
            return Some(line[first_q + 1..first_q + 1 + last_q].to_string());
        }
    }
    line.split_whitespace().nth(1).map(|s| s.to_string())
}

fn parse_cue_mode(mode: &str) -> TrackMode {
    match mode.to_ascii_uppercase().as_str() {
        "AUDIO" => TrackMode::Audio,
        "MODE1/2048" => TrackMode::Mode1_2048,
        "MODE1/2352" => TrackMode::Mode1_2352,
        "MODE2/2336" => TrackMode::Mode2_2336,
        "MODE2/2352" => TrackMode::Mode2_2352,
        "CDI/2352" => TrackMode::Cdi2352,
        _ => TrackMode::Audio,
    }
}
