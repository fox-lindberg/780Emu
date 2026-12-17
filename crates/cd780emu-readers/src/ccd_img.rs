//! CloneCD (.ccd / .img / .sub) full-archival disc image reader.
//! Parses INI-style `.ccd` descriptor, reads 2352-byte `.img` sectors and 96-byte `.sub` packets.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

/// Disc image backed by CloneCD `.ccd` + `.img` + optional `.sub`.
pub struct CcdImage {
    toc: DiscToc,
    img_file: Mutex<File>,
    sub_file: Option<Mutex<File>>,
}

impl CcdImage {
    pub fn open(ccd_path: &Path) -> Result<Self, DriveError> {
        let content = std::fs::read_to_string(ccd_path)?;
        let img_path = ccd_path.with_extension("img");
        let img_file = File::open(&img_path)?;
        let total_sectors = (img_file.metadata()?.len() / RAW_SECTOR_BYTES as u64) as i32;

        let sub_path = ccd_path.with_extension("sub");
        let sub_file = if sub_path.exists() {
            Some(Mutex::new(File::open(&sub_path)?))
        } else {
            None
        };

        // Parse INI sections: [Entry N] and [TRACK N]
        let mut section = String::new();
        let mut entries: BTreeMap<usize, BTreeMap<String, String>> = BTreeMap::new();
        let mut track_sections: BTreeMap<u8, BTreeMap<String, String>> = BTreeMap::new();

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].to_string();
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim().to_ascii_uppercase();
                let val = v.trim().to_string();
                if let Some(rest) = section.strip_prefix("Entry ") {
                    if let Ok(idx) = rest.trim().parse::<usize>() {
                        entries.entry(idx).or_default().insert(key, val);
                    }
                } else if let Some(rest) = section.strip_prefix("TRACK ") {
                    if let Ok(tnum) = rest.trim().parse::<u8>() {
                        track_sections.entry(tnum).or_default().insert(key, val);
                    }
                }
            }
        }

        let mut track_starts: Vec<(u8, u8, i32)> = Vec::new(); // (track_num, control, plba)
        let mut lead_out_lba = total_sectors;

        for map in entries.values() {
            let point = map
                .get("POINT")
                .and_then(|s| parse_hex_or_dec(s))
                .unwrap_or(0);
            let control = map
                .get("CONTROL")
                .and_then(|s| parse_hex_or_dec(s))
                .unwrap_or(0) as u8;
            let plba = map
                .get("PLBA")
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(0);

            if (1..=99).contains(&point) {
                track_starts.push((point as u8, control, plba));
            } else if point == 0xA2 {
                lead_out_lba = plba.min(total_sectors);
            }
        }

        track_starts.sort_by_key(|(n, _, _)| *n);

        let mut tracks = Vec::new();
        for (i, &(tnum, control, start_lba)) in track_starts.iter().enumerate() {
            let end_lba = track_starts
                .get(i + 1)
                .map(|(_, _, next_lba)| *next_lba)
                .unwrap_or(lead_out_lba);

            let mode_num = track_sections
                .get(&tnum)
                .and_then(|m| m.get("MODE"))
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or_else(|| if (control & 0x04) != 0 { 1 } else { 0 });

            let mode = match mode_num {
                0 => TrackMode::Audio,
                1 => TrackMode::Mode1_2352,
                2 => TrackMode::Mode2_2352,
                _ => TrackMode::Audio,
            };

            let flags = TrackFlags {
                pre_emphasis: (control & 0x01) != 0 && mode.is_audio(),
                digital_copy_permitted: (control & 0x02) != 0,
                four_channel: (control & 0x08) != 0,
            };

            let index0 = track_sections
                .get(&tnum)
                .and_then(|m| m.get("INDEX 0"))
                .and_then(|s| s.parse::<i32>().ok());

            let mut indices = Vec::new();
            if let Some(p) = index0 {
                indices.push(IndexPoint { index: 0, lba: p });
            }
            indices.push(IndexPoint {
                index: 1,
                lba: start_lba,
            });

            tracks.push(TrackEntry {
                number: tnum,
                mode,
                flags,
                start_lba,
                pregap_lba: index0,
                end_lba,
                indices,
                isrc: None,
                title: None,
                performer: None,
            });
        }

        let completeness = if sub_file.is_some() {
            ArchivalCompleteness::FullArchivalWithSubchannel
        } else {
            ArchivalCompleteness::PartialMetadataSynthesizedSub
        };

        let toc = DiscToc {
            format_name: "CloneCD (CCD/IMG/SUB)".to_string(),
            completeness: Some(completeness),
            mcn: None,
            title: None,
            performer: None,
            total_sectors,
            lead_out_lba,
            tracks,
            has_htoa: false,
            ..Default::default()
        };

        Ok(Self {
            toc,
            img_file: Mutex::new(img_file),
            sub_file,
        })
    }
}

impl DiscImage for CcdImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        if lba < 0 || lba >= self.toc.total_sectors {
            return Err(DriveError::OutOfRange(lba));
        }
        let mut file = self.img_file.lock().unwrap();
        file.seek(SeekFrom::Start((lba as u64) * RAW_SECTOR_BYTES as u64))?;
        file.read_exact(out)?;
        Ok(())
    }

    fn read_subchannel(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        let Some(sub_mutex) = &self.sub_file else {
            return Ok(false);
        };
        if lba < 0 || lba >= self.toc.total_sectors {
            return Ok(false);
        }
        let mut file = sub_mutex.lock().unwrap();
        file.seek(SeekFrom::Start((lba as u64) * SUBCHANNEL_BYTES as u64))?;
        match file.read_exact(out) {
            Ok(()) => Ok(true),
            Err(_) => Ok(false),
        }
    }
}

fn parse_hex_or_dec(s: &str) -> Option<u32> {
    let trimmed = s.trim();
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u32>().ok()
    }
}
