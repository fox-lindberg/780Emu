//! Yellow Book (.iso) 2048-byte CD-ROM reader and pure-Rust ISO-9660 / Joliet directory browser.

use cd780emu_core::{
    ArchivalCompleteness, DiscBookType, DiscImage, DiscToc, DriveError, DriveSimulator,
    IndexPoint, TrackEntry, TrackFlags, TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

/// Standard 2048-byte/sector Yellow Book ISO-9660 image.
pub struct IsoImage {
    toc: DiscToc,
    file: Mutex<File>,
}

impl IsoImage {
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let sectors = (len / 2048) as i32;

        let toc = DiscToc {
            format_name: "Yellow Book ISO-9660 (.iso)".to_string(),
            completeness: Some(ArchivalCompleteness::PartialMetadataSynthesizedSub),
            mcn: None,
            title: None,
            performer: None,
            total_sectors: sectors,
            lead_out_lba: sectors,
            tracks: vec![TrackEntry {
                number: 1,
                mode: TrackMode::Mode1_2048,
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
            book_type: DiscBookType::YellowBook,
            atip: None,
        };

        Ok(Self {
            toc,
            file: Mutex::new(file),
        })
    }
}

impl DiscImage for IsoImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        if lba < 0 || lba >= self.toc.total_sectors {
            return Err(DriveError::OutOfRange(lba));
        }
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start((lba as u64) * 2048))?;
        out.fill(0);
        f.read_exact(&mut out[..2048])?;
        Ok(())
    }

    fn read_subchannel(&self, _lba: i32, _out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        Ok(false)
    }
}

/// Entry parsed from an ISO-9660 / Joliet root directory.
#[derive(Debug, Clone)]
pub struct IsoFileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u32,
    pub start_lba: u32,
}

/// Reads the ISO-9660 / Joliet root directory from the active data track of `drive`.
pub fn browse_iso_root(drive: &mut DriveSimulator) -> Vec<IsoFileEntry> {
    let Some(toc) = drive.active_toc.clone() else {
        return Vec::new();
    };
    let Some(data_trk) = toc.tracks.iter().find(|t| !t.mode.is_audio()) else {
        return Vec::new();
    };

    let user_off = match data_trk.mode {
        TrackMode::Mode1_2048 => 0usize,
        TrackMode::Mode1_2352 => 16usize,
        TrackMode::Mode2_2352 | TrackMode::Mode2Form1 => 24usize,
        TrackMode::Mode2_2336 | TrackMode::Mode2Form2 => 8usize,
        _ => 0usize,
    };

    let mut raw = [0u8; RAW_SECTOR_BYTES];
    let mut root_lba = 0u32;
    let mut root_size = 0u32;

    // Scan Volume Descriptors starting at data_trk.start_lba + 16.
    for vd in 0..16 {
        let lba = data_trk.start_lba + 16 + vd;
        if lba >= data_trk.end_lba {
            break;
        }
        if drive.read_raw_sector(lba, &mut raw).is_err() {
            break;
        }
        let sec = &raw[user_off..user_off + 2048];
        if &sec[1..6] != b"CD001" {
            break;
        }
        if sec[0] == 1 {
            // Primary Volume Descriptor
            root_lba = u32::from_le_bytes(sec[158..162].try_into().unwrap());
            root_size = u32::from_le_bytes(sec[166..170].try_into().unwrap());
        } else if sec[0] == 255 {
            break;
        }
    }

    if root_lba == 0 || root_size == 0 {
        return Vec::new();
    }

    let mut entries = Vec::new();
    let dir_sectors = root_size.div_ceil(2048).min(16);
    for s in 0..dir_sectors {
        let lba = (root_lba + s) as i32;
        if drive.read_raw_sector(lba, &mut raw).is_err() {
            break;
        }
        let sec = &raw[user_off..user_off + 2048];
        let mut pos = 0usize;
        while pos < 2048 {
            let rec_len = sec[pos] as usize;
            if rec_len == 0 {
                break;
            }
            if pos + rec_len > 2048 || rec_len < 34 {
                break;
            }
            let extent_lba = u32::from_le_bytes(sec[pos + 2..pos + 6].try_into().unwrap());
            let data_len = u32::from_le_bytes(sec[pos + 10..pos + 14].try_into().unwrap());
            let flags = sec[pos + 25];
            let id_len = sec[pos + 32] as usize;
            if pos + 33 + id_len <= pos + rec_len {
                let id_bytes = &sec[pos + 33..pos + 33 + id_len];
                if id_bytes != [0x00] && id_bytes != [0x01] {
                    let name = String::from_utf8_lossy(id_bytes)
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .to_string();
                    if !name.is_empty() {
                        entries.push(IsoFileEntry {
                            name,
                            is_dir: (flags & 0x02) != 0,
                            size_bytes: data_len,
                            start_lba: extent_lba,
                        });
                    }
                }
            }
            pos += rec_len;
        }
    }

    entries
}
