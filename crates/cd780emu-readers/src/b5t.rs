//! Pure-Rust BlindWrite 5/6 (.b5t / .b5i, .b6t / .b6i) disc image reader.
//! Parses BlindWrite binary TOC descriptors and reads 2352-byte or 2448-byte (.b5i/.b6i) images.

use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, RAW_WITH_SUB_BYTES, SUBCHANNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

/// Disc image backed by BlindWrite 5/6 `.b5t`/`.b5i` or `.b6t`/`.b6i`.
pub struct BlindWriteImage {
    toc: DiscToc,
    img_file: Mutex<File>,
    sector_stride: usize,
    has_sub: bool,
}

impl BlindWriteImage {
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        let (toc_path, img_path) = match ext.as_str() {
            "b5t" => (path.to_path_buf(), path.with_extension("b5i")),
            "b5i" => (path.with_extension("b5t"), path.to_path_buf()),
            "b6t" => (path.to_path_buf(), path.with_extension("b6i")),
            "b6i" => (path.with_extension("b6t"), path.to_path_buf()),
            _ => {
                return Err(DriveError::Parse(format!(
                    "Unsupported BlindWrite extension '.{ext}'"
                )))
            }
        };

        let img_file = File::open(&img_path)?;
        let img_len = img_file.metadata()?.len();

        // Detect whether image has 2448-byte (main + 96 sub) or 2352-byte sectors.
        let (sector_stride, has_sub) = if img_len % RAW_WITH_SUB_BYTES as u64 == 0 {
            (RAW_WITH_SUB_BYTES, true)
        } else {
            (RAW_SECTOR_BYTES, false)
        };
        let total_sectors = (img_len / sector_stride as u64) as i32;

        let mut tracks = Vec::new();
        if toc_path.exists() {
            if let Ok(toc_bytes) = std::fs::read(&toc_path) {
                tracks = parse_bw_toc_tracks(&toc_bytes, total_sectors);
            }
        }

        if tracks.is_empty() {
            tracks.push(TrackEntry {
                number: 1,
                mode: TrackMode::Audio,
                flags: TrackFlags::default(),
                start_lba: 0,
                pregap_lba: None,
                end_lba: total_sectors,
                indices: vec![IndexPoint { index: 1, lba: 0 }],
                isrc: None,
                title: None,
                performer: None,
            });
        }

        let toc = DiscToc {
            format_name: format!("BlindWrite 5/6 (.{ext})"),
            completeness: Some(if has_sub {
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
            img_file: Mutex::new(img_file),
            sector_stride,
            has_sub,
        })
    }
}

impl DiscImage for BlindWriteImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        if lba < 0 || lba >= self.toc.total_sectors {
            return Err(DriveError::OutOfRange(lba));
        }
        let mut f = self.img_file.lock().unwrap();
        f.seek(SeekFrom::Start((lba as u64) * self.sector_stride as u64))?;
        f.read_exact(out)?;
        Ok(())
    }

    fn read_subchannel(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        if !self.has_sub || lba < 0 || lba >= self.toc.total_sectors {
            return Ok(false);
        }
        let mut f = self.img_file.lock().unwrap();
        let off = (lba as u64) * self.sector_stride as u64 + RAW_SECTOR_BYTES as u64;
        f.seek(SeekFrom::Start(off))?;
        f.read_exact(out)?;
        Ok(true)
    }
}

/// Scans BlindWrite 5/6 `.b5t`/`.b6t` descriptor for 16-byte raw TOC entries
/// (ADR/Control, Point 1..99, PMIN/PSEC/PFRAME).
fn parse_bw_toc_tracks(data: &[u8], total_sectors: i32) -> Vec<TrackEntry> {
    let mut raw_points: Vec<(u8, u8, i32)> = Vec::new();
    // BlindWrite 5/6 descriptors store track entries with 0x01/0x02/0x14 control+ADR
    // followed by track number 1..99 and MSF/LBA offsets.
    for win in data.windows(16) {
        let adr_ctrl = win[0];
        let tno = win[1];
        let point = win[2];
        if tno == 0x00 && (1..=99).contains(&point) && (adr_ctrl & 0x0F) == 0x01 {
            let pmin = win[8];
            let psec = win[9];
            let pframe = win[10];
            if pmin < 99 && psec < 60 && pframe < 75 {
                let lba = ((pmin as i32) * 60 * 75 + (psec as i32) * 75 + (pframe as i32)) - 150;
                if lba >= 0 && lba < total_sectors {
                    if !raw_points.iter().any(|(p, _, _)| *p == point) {
                        raw_points.push((point, adr_ctrl >> 4, lba));
                    }
                }
            }
        }
    }

    raw_points.sort_by_key(|(p, _, _)| *p);
    let mut tracks = Vec::new();
    for (i, &(num, ctrl, start_lba)) in raw_points.iter().enumerate() {
        let end_lba = raw_points
            .get(i + 1)
            .map(|(_, _, next)| *next)
            .unwrap_or(total_sectors);
        let is_data = (ctrl & 0x04) != 0;
        let mode = if is_data {
            TrackMode::Mode1_2352
        } else {
            TrackMode::Audio
        };
        tracks.push(TrackEntry {
            number: num,
            mode,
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
