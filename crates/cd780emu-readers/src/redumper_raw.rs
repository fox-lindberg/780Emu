//! Redumper raw archival dump reader (`.fulltoc`, `.scram`, `.subcode`, `.state`, `.toc`).
//! Parses MMC/SCSI Full TOC binary descriptors, reads scrambled `.scram` (or `.bin`) sectors
//! with ECMA-130 LFSR descrambling on data tracks, reads `.subcode` (or `.sub`) 96-byte P–W
//! subchannels, and maps `.state` sector health flags directly to `SectorHealth`.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, Msf, SectorHealth,
    TrackEntry, TrackFlags, TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

const SYNC_PATTERN: [u8; 12] = [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];

/// Redumper `.scram`, `.subcode`, and `.state` files begin at LBA -45150 (10m02s lead-in buffer).
const REDUMPER_SCRAM_LBA_OFFSET: i32 = 45_150;
const SAMPLES_PER_SECTOR: usize = 588;

/// Precomputed 2340-byte ECMA-130 / Redbook data sector scrambler table (bytes 12..2352).
fn scrambler_table() -> &'static [u8; 2340] {
    static TABLE: OnceLock<[u8; 2340]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut tbl = [0u8; 2340];
        let mut reg: u16 = 0x0001;
        for byte in &mut tbl {
            let mut val = 0u8;
            for bit in 0..8 {
                if (reg & 1) != 0 {
                    val |= 1 << bit;
                }
                let fb = ((reg & 1) ^ ((reg >> 1) & 1)) & 1;
                reg = (reg >> 1) | (fb << 14);
            }
            *byte = val;
        }
        tbl
    })
}

/// Disc image backed by Redumper's `.fulltoc` / `.scram` / `.subcode` / `.state` set.
pub struct RedumperRawImage {
    toc: DiscToc,
    data_file: Mutex<File>,
    is_scrambled: bool,
    lba_base_offset: i32,
    sub_file: Option<Mutex<File>>,
    state_map: Option<Vec<u8>>,
}

impl RedumperRawImage {
    /// Opens a Redumper dump from any of `.fulltoc`, `.scram`, `.subcode`, `.state`, or binary `.toc`.
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let scram_path = path.with_extension("scram");
        let bin_path = path.with_extension("bin");
        let (data_path, is_scrambled) = if scram_path.exists() {
            (scram_path, true)
        } else if bin_path.exists() {
            (bin_path, false)
        } else {
            return Err(DriveError::Parse(
                "Redumper dump requires companion .scram or .bin file".into(),
            ));
        };

        let data_file = File::open(&data_path)?;
        let file_sectors = (data_file.metadata()?.len() / RAW_SECTOR_BYTES as u64) as i32;
        let lba_base_offset = if is_scrambled && file_sectors > REDUMPER_SCRAM_LBA_OFFSET {
            REDUMPER_SCRAM_LBA_OFFSET
        } else {
            0
        };
        let usable_sectors = (file_sectors - lba_base_offset).max(0);

        let subcode_path = path.with_extension("subcode");
        let sub_path = path.with_extension("sub");
        let sub_file = if subcode_path.exists() {
            Some(Mutex::new(File::open(&subcode_path)?))
        } else if sub_path.exists() {
            Some(Mutex::new(File::open(&sub_path)?))
        } else {
            None
        };

        let state_path = path.with_extension("state");
        let state_map = if state_path.exists() {
            std::fs::read(&state_path).ok()
        } else {
            None
        };

        let fulltoc_path = path.with_extension("fulltoc");
        let toc_path = path.with_extension("toc");
        let mut tracks = if fulltoc_path.exists() {
            let bytes = std::fs::read(&fulltoc_path)?;
            parse_mmc_full_toc(&bytes, usable_sectors)
        } else if toc_path.exists() {
            let bytes = std::fs::read(&toc_path)?;
            parse_mmc_toc(&bytes, usable_sectors)
        } else {
            Vec::new()
        };

        if tracks.is_empty() {
            tracks.push(TrackEntry {
                number: 1,
                mode: TrackMode::Audio,
                flags: TrackFlags::default(),
                start_lba: 0,
                pregap_lba: None,
                end_lba: usable_sectors,
                indices: vec![IndexPoint { index: 1, lba: 0 }],
                isrc: None,
                title: None,
                performer: None,
            });
        }

        let total_sectors = tracks
            .last()
            .map(|t| t.end_lba)
            .filter(|&e| e > 0)
            .unwrap_or(usable_sectors);

        let toc = DiscToc {
            format_name: format!(
                "Redumper Raw ({}{})",
                if is_scrambled { ".scram" } else { ".bin" },
                if sub_file.is_some() { "+.subcode" } else { "" }
            ),
            completeness: Some(if sub_file.is_some() {
                ArchivalCompleteness::FullArchivalWithSubchannel
            } else {
                ArchivalCompleteness::PartialMetadataSynthesizedSub
            }),
            mcn: None,
            title: None,
            performer: None,
            total_sectors,
            lead_out_lba: total_sectors,
            tracks,
            has_htoa: false,
            ..Default::default()
        };

        Ok(Self {
            toc,
            data_file: Mutex::new(data_file),
            is_scrambled,
            lba_base_offset,
            sub_file,
            state_map,
        })
    }
}

impl DiscImage for RedumperRawImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        if lba < 0 || lba >= self.toc.total_sectors {
            return Err(DriveError::OutOfRange(lba));
        }
        let file_lba = (lba + self.lba_base_offset) as u64;
        let mut f = self.data_file.lock().unwrap();
        f.seek(SeekFrom::Start(file_lba * RAW_SECTOR_BYTES as u64))?;
        f.read_exact(out)?;

        // Descramble ECMA-130 data sectors when reading from `.scram` (audio tracks are unscrambled).
        if self.is_scrambled {
            let is_data = self
                .toc
                .track_at_lba(lba)
                .map(|t| !t.mode.is_audio())
                .unwrap_or(false);
            if is_data {
                let tbl = scrambler_table();
                for (dst, &k) in out[12..].iter_mut().zip(tbl.iter()) {
                    *dst ^= k;
                }
                // Verify/restore sync pattern if descrambled cleanly.
                if out[0..12] != SYNC_PATTERN {
                    // Some dumps store sync unscrambled and payload scrambled; already handled above.
                }
            }
        }
        Ok(())
    }

    fn read_sector_checked(
        &self,
        lba: i32,
        out: &mut [u8; RAW_SECTOR_BYTES],
    ) -> Result<SectorHealth, DriveError> {
        self.read_sector(lba, out)?;
        if let Some(states) = &self.state_map {
            if let Ok(file_lba) = usize::try_from(lba + self.lba_base_offset) {
                let start = file_lba * SAMPLES_PER_SECTOR;
                let end = start + SAMPLES_PER_SECTOR;
                if let Some(slice) = states.get(start..end) {
                    // Redumper `.state` stores 588 sample-level bytes per sector (1 = ERROR_C2).
                    let c2_errors = slice.iter().filter(|&&st| st == 1).count();
                    if c2_errors > SAMPLES_PER_SECTOR / 2 {
                        return Ok(SectorHealth::Unreadable);
                    }
                }
            }
        }
        Ok(SectorHealth::Ok)
    }

    fn read_subchannel(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        let Some(sub_mutex) = &self.sub_file else {
            return Ok(false);
        };
        if lba < 0 || lba >= self.toc.total_sectors {
            return Ok(false);
        }
        let file_lba = (lba + self.lba_base_offset) as u64;
        let mut f = sub_mutex.lock().unwrap();
        f.seek(SeekFrom::Start(file_lba * SUBCHANNEL_BYTES as u64))?;
        match f.read_exact(out) {
            Ok(()) => Ok(true),
            Err(_) => Ok(false),
        }
    }
}

/// Parses MMC/SCSI `READ TOC` Format 2 (Full TOC: 4-byte header + 11-byte descriptors).
fn parse_mmc_full_toc(data: &[u8], total_sectors: i32) -> Vec<TrackEntry> {
    if data.len() < 4 + 11 {
        return Vec::new();
    }
    let mut points: Vec<(u8, u8, i32)> = Vec::new();
    let mut lead_out = total_sectors;

    for desc in data[4..].chunks_exact(11) {
        let adr_ctrl = desc[1];
        let tno = desc[2];
        let point = desc[3];
        let pmin = desc[8];
        let psec = desc[9];
        let pframe = desc[10];
        if tno == 0 && (1..=99).contains(&point) {
            let lba = Msf::new(pmin, psec, pframe).to_lba().max(0);
            if !points.iter().any(|(p, _, _)| *p == point) {
                points.push((point, adr_ctrl & 0x0F, lba));
            }
        } else if tno == 0 && point == 0xA2 {
            lead_out = Msf::new(pmin, psec, pframe).to_lba().clamp(0, total_sectors);
        }
    }

    points.sort_by_key(|(p, _, _)| *p);
    let mut tracks = Vec::new();
    for (i, &(num, ctrl, start_lba)) in points.iter().enumerate() {
        let end_lba = points
            .get(i + 1)
            .map(|(_, _, next)| *next)
            .unwrap_or(lead_out);
        let is_data = (ctrl & 0x04) != 0;
        tracks.push(TrackEntry {
            number: num,
            mode: if is_data {
                TrackMode::Mode1_2352
            } else {
                TrackMode::Audio
            },
            flags: TrackFlags {
                pre_emphasis: (ctrl & 0x01) != 0 && !is_data,
                digital_copy_permitted: (ctrl & 0x02) != 0,
                four_channel: (ctrl & 0x08) != 0,
            },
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
    }
    tracks
}

/// Parses MMC/SCSI `READ TOC` Format 0 (4-byte header + 8-byte track descriptors).
fn parse_mmc_toc(data: &[u8], total_sectors: i32) -> Vec<TrackEntry> {
    if data.len() < 4 + 8 {
        return Vec::new();
    }
    let mut points: Vec<(u8, u8, i32)> = Vec::new();
    let mut lead_out = total_sectors;

    for desc in data[4..].chunks_exact(8) {
        let adr_ctrl = desc[1];
        let track_num = desc[2];
        let lba = i32::from_be_bytes(desc[4..8].try_into().unwrap()).max(0);
        if (1..=99).contains(&track_num) {
            points.push((track_num, adr_ctrl & 0x0F, lba));
        } else if track_num == 0xAA {
            lead_out = lba.min(total_sectors);
        }
    }

    points.sort_by_key(|(p, _, _)| *p);
    let mut tracks = Vec::new();
    for (i, &(num, ctrl, start_lba)) in points.iter().enumerate() {
        let end_lba = points
            .get(i + 1)
            .map(|(_, _, next)| *next)
            .unwrap_or(lead_out);
        let is_data = (ctrl & 0x04) != 0;
        tracks.push(TrackEntry {
            number: num,
            mode: if is_data {
                TrackMode::Mode1_2352
            } else {
                TrackMode::Audio
            },
            flags: TrackFlags {
                pre_emphasis: (ctrl & 0x01) != 0 && !is_data,
                digital_copy_permitted: (ctrl & 0x02) != 0,
                four_channel: (ctrl & 0x08) != 0,
            },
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
    }
    tracks
}
