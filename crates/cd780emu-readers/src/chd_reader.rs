//! MAME CHD (.chd) full-archival CD-ROM reader via the pure-Rust `chd` crate.
//! Parses CHTR / CHT2 track metadata and reads 2448-byte (2352 main + 96 sub) CD hunks.

use chd::metadata::MetadataTag;
use chd::Chd;
use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, RAW_WITH_SUB_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Mutex;

/// CD-ROM frame stride inside CHD hunks (2352 bytes main + 96 bytes raw subchannel).
const CHD_CD_FRAME_SIZE: usize = RAW_WITH_SUB_BYTES;

/// Disc image backed by a MAME `.chd` file.
pub struct ChdImage {
    toc: DiscToc,
    chd: Mutex<Chd<BufReader<File>>>,
    frames_per_hunk: usize,
    hunk_buf: Mutex<Vec<u8>>,
    cached_hunk_idx: Mutex<Option<u32>>,
    track_chd_offsets: Vec<(i32, i32, i32)>, // (disc_start_lba, disc_end_lba, chd_lba_offset)
}

impl ChdImage {
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let file = BufReader::new(File::open(path)?);
        let mut chd = Chd::open(file, None)
            .map_err(|e| DriveError::Parse(format!("CHD open failed: {e:?}")))?;

        let hunk_bytes = chd.header().hunk_size() as usize;
        let frames_per_hunk = (hunk_bytes / CHD_CD_FRAME_SIZE).max(1);

        let mut tracks = Vec::new();
        let mut track_chd_offsets = Vec::new();
        let mut disc_lba: i32 = 0;
        let mut chd_lba: i32 = 0;

        // Parse CHTR / CHT2 metadata entries from the CHD header.
        let mut meta_refs: Vec<String> = Vec::new();
        let meta_tags: Vec<_> = chd.metadata_refs().collect();
        for meta in meta_tags {
            let tag = meta.metatag().to_be_bytes();
            if &tag == b"CHTR" || &tag == b"CHT2" || &tag == b"CHCD" {
                if let Ok(m) = meta.read(chd.inner()) {
                    if let Ok(text) = String::from_utf8(m.value) {
                        meta_refs.push(text.trim_end_matches('\0').to_string());
                    }
                }
            }
        }

        for meta_str in &meta_refs {
            if let Some(parsed) = parse_chd_track_meta(meta_str) {
                let pregap_lba = if parsed.pregap > 0 {
                    Some(disc_lba)
                } else {
                    None
                };
                let start_lba = disc_lba + parsed.pregap;
                let end_lba = disc_lba + parsed.frames;

                let mut indices = Vec::new();
                if let Some(p) = pregap_lba {
                    indices.push(IndexPoint { index: 0, lba: p });
                }
                indices.push(IndexPoint {
                    index: 1,
                    lba: start_lba,
                });

                tracks.push(TrackEntry {
                    number: parsed.track_num,
                    mode: parsed.mode,
                    flags: TrackFlags::default(),
                    start_lba,
                    pregap_lba,
                    end_lba,
                    indices,
                    isrc: None,
                    title: None,
                    performer: None,
                });

                track_chd_offsets.push((disc_lba, end_lba, chd_lba - disc_lba));
                disc_lba = end_lba;
                // CHD pads each track to a 4-frame boundary in CHD v5.
                let padded_frames = (parsed.frames + 3) & !3;
                chd_lba += padded_frames;
            }
        }

        if tracks.is_empty() {
            // Fallback: treat entire CHD as a single Mode 1 / Audio stream.
            let total = (chd.header().hunk_count() as usize * frames_per_hunk) as i32;
            tracks.push(TrackEntry {
                number: 1,
                mode: TrackMode::Audio,
                flags: TrackFlags::default(),
                start_lba: 0,
                pregap_lba: None,
                end_lba: total,
                indices: vec![IndexPoint { index: 1, lba: 0 }],
                isrc: None,
                title: None,
                performer: None,
            });
            track_chd_offsets.push((0, total, 0));
            disc_lba = total;
        }

        let toc = DiscToc {
            format_name: "MAME CHD (.chd)".to_string(),
            completeness: Some(ArchivalCompleteness::FullArchivalWithSubchannel),
            mcn: None,
            title: None,
            performer: None,
            total_sectors: disc_lba,
            lead_out_lba: disc_lba,
            tracks,
            has_htoa: false,
            ..Default::default()
        };

        Ok(Self {
            toc,
            chd: Mutex::new(chd),
            frames_per_hunk,
            hunk_buf: Mutex::new(vec![0u8; hunk_bytes]),
            cached_hunk_idx: Mutex::new(None),
            track_chd_offsets,
        })
    }

    fn map_disc_to_chd_lba(&self, lba: i32) -> Option<i32> {
        for &(start, end, offset) in &self.track_chd_offsets {
            if lba >= start && lba < end {
                return Some(lba + offset);
            }
        }
        None
    }

    fn read_frame_raw(&self, lba: i32) -> Result<Vec<u8>, DriveError> {
        let chd_lba = self
            .map_disc_to_chd_lba(lba)
            .ok_or(DriveError::OutOfRange(lba))?;
        let hunk_idx = (chd_lba as usize / self.frames_per_hunk) as u32;
        let frame_in_hunk = chd_lba as usize % self.frames_per_hunk;

        let mut cached = self.cached_hunk_idx.lock().unwrap();
        let mut hunk_buf = self.hunk_buf.lock().unwrap();
        if *cached != Some(hunk_idx) {
            let mut chd = self.chd.lock().unwrap();
            let mut hunk = chd
                .hunk(hunk_idx)
                .map_err(|e| DriveError::Parse(format!("CHD hunk {hunk_idx} error: {e:?}")))?;
            let mut cmp_buf = Vec::new();
            hunk.read_hunk_in(&mut cmp_buf, &mut hunk_buf)
                .map_err(|e| DriveError::Parse(format!("CHD decompress error: {e:?}")))?;
            *cached = Some(hunk_idx);
        }

        let start = frame_in_hunk * CHD_CD_FRAME_SIZE;
        let end = (start + CHD_CD_FRAME_SIZE).min(hunk_buf.len());
        Ok(hunk_buf[start..end].to_vec())
    }
}

impl DiscImage for ChdImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        let frame = self.read_frame_raw(lba)?;
        if frame.len() >= RAW_SECTOR_BYTES {
            out.copy_from_slice(&frame[..RAW_SECTOR_BYTES]);
        } else {
            out.fill(0);
            out[..frame.len()].copy_from_slice(&frame);
        }
        // MAME CHD stores CD-DA audio tracks as big-endian 16-bit PCM; byte-swap to little-endian.
        let is_audio = self
            .toc
            .track_at_lba(lba)
            .map(|t| t.mode.is_audio())
            .unwrap_or(false);
        if is_audio {
            for pair in out.chunks_exact_mut(2) {
                pair.swap(0, 1);
            }
        }
        Ok(())
    }

    fn read_subchannel(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        let frame = self.read_frame_raw(lba)?;
        if frame.len() >= RAW_WITH_SUB_BYTES {
            out.copy_from_slice(&frame[RAW_SECTOR_BYTES..RAW_WITH_SUB_BYTES]);
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

struct ParsedChdTrack {
    track_num: u8,
    mode: TrackMode,
    frames: i32,
    pregap: i32,
}

fn parse_chd_track_meta(meta: &str) -> Option<ParsedChdTrack> {
    // Example: "TRACK:1 TYPE:AUDIO SUBTYPE:RW FRAMES:12345 PAD:0 PREGAP:150 PGTYPE:MODE1 PGSUB:RW POSTGAP:0"
    let mut track_num = 1u8;
    let mut mode = TrackMode::Audio;
    let mut frames = 0i32;
    let mut pregap = 0i32;

    for tok in meta.split_whitespace() {
        if let Some((k, v)) = tok.split_once(':') {
            match k {
                "TRACK" => track_num = v.parse().unwrap_or(1),
                "TYPE" => {
                    mode = match v {
                        "AUDIO" => TrackMode::Audio,
                        "MODE1" => TrackMode::Mode1_2048,
                        "MODE1_RAW" => TrackMode::Mode1_2352,
                        "MODE2" => TrackMode::Mode2_2336,
                        "MODE2_RAW" => TrackMode::Mode2_2352,
                        "MODE2_FORM1" => TrackMode::Mode2Form1,
                        "MODE2_FORM2" => TrackMode::Mode2Form2,
                        _ => TrackMode::Audio,
                    };
                }
                "FRAMES" => frames = v.parse().unwrap_or(0),
                "PREGAP" => pregap = v.parse().unwrap_or(0),
                _ => {}
            }
        }
    }

    if frames > 0 {
        Some(ParsedChdTrack {
            track_num,
            mode,
            frames,
            pregap,
        })
    } else {
        None
    }
}
