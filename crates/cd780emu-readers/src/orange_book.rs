//! Orange Book (CD-R / CD-RW) writable image container (`.reborange`) and background burner.
//! Stores ATIP metadata + DiscToc in a 4096-byte JSON header followed by 2352-byte sectors.
//! Supports Simulated Burn Speed (1x–52x pacing) and Unthrottled Storage-style writes,
//! Open/Multisession vs Finalized discs, and CD-RW erasing.

use parking_lot::Mutex;
use cd780emu_core::{
    ArchivalCompleteness, AtipMetadata, BurnProgress, DiscBookType, DiscImage, DiscToc,
    DriveError, IndexPoint, OrangeBookMediaType, OrangeBookState, OrangeWriteMode, StagedItem,
    TrackEntry, TrackFlags, TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const HEADER_SIZE: u64 = 4096;
const MAGIC: &[u8; 8] = b"REBORANG";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OrangeHeader {
    toc: DiscToc,
}

/// Creates a new blank `.reborange` CD-R or CD-RW image with ATIP metadata.
pub fn create_blank_orange_disc(
    path: &Path,
    media_type: OrangeBookMediaType,
    capacity_sectors: i32,
    rated_max_speed_x: u8,
) -> Result<(), DriveError> {
    let atip = AtipMetadata {
        media_type,
        state: OrangeBookState::Blank,
        capacity_sectors,
        used_sectors: 0,
        rated_max_speed_x,
        sessions_count: 0,
    };

    let toc = DiscToc {
        format_name: format!("Orange Book {} (.reborange)", media_type.label()),
        completeness: Some(ArchivalCompleteness::PartialMetadataSynthesizedSub),
        mcn: None,
        title: Some(format!("Blank {}", media_type.label())),
        performer: None,
        total_sectors: 0,
        lead_out_lba: 0,
        tracks: Vec::new(),
        has_htoa: false,
        book_type: DiscBookType::OrangeBook,
        atip: Some(atip),
    };

    let mut file = File::create(path)?;
    write_header(&mut file, &OrangeHeader { toc })?;
    Ok(())
}

/// Erases a CD-RW `.reborange` image back to `Blank` state.
pub fn erase_orange_cdrw(path: &Path) -> Result<(), DriveError> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut hdr = read_header(&mut file)?;
    let Some(atip) = hdr.toc.atip.as_mut() else {
        return Err(DriveError::Parse("Not an Orange Book image".into()));
    };
    if atip.media_type != OrangeBookMediaType::CdRw {
        return Err(DriveError::Parse("Only CD-RW media can be erased".into()));
    }
    atip.state = OrangeBookState::Blank;
    atip.used_sectors = 0;
    atip.sessions_count = 0;
    hdr.toc.tracks.clear();
    hdr.toc.total_sectors = 0;
    hdr.toc.lead_out_lba = 0;
    file.set_len(HEADER_SIZE)?;
    write_header(&mut file, &hdr)?;
    Ok(())
}

/// Finalizes an Open Session Orange Book disc.
pub fn finalize_orange_disc(path: &Path) -> Result<(), DriveError> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut hdr = read_header(&mut file)?;
    if let Some(atip) = hdr.toc.atip.as_mut() {
        atip.state = OrangeBookState::Finalized;
    }
    write_header(&mut file, &hdr)?;
    Ok(())
}

/// Burns staged data/audio items to an Orange Book `.reborange` image.
pub fn burn_staged_items(
    path: &Path,
    items: &[StagedItem],
    write_mode: OrangeWriteMode,
    speed_x: f32,
    finalize: bool,
    progress: Arc<Mutex<BurnProgress>>,
) -> Result<(), DriveError> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut hdr = read_header(&mut file)?;
    let Some(atip) = hdr.toc.atip.clone() else {
        return Err(DriveError::Parse("Not an Orange Book image".into()));
    };
    if atip.state == OrangeBookState::Finalized {
        return Err(DriveError::Parse("Disc is already finalized".into()));
    }

    let mut data_files = Vec::new();
    let mut empty_dirs = Vec::new();
    let mut audio_tracks = Vec::new();
    for item in items {
        match item {
            StagedItem::DataFile {
                host_path,
                disc_name,
                ..
            } => data_files.push((host_path.clone(), disc_name.clone())),
            StagedItem::EmptyDir { disc_path } => empty_dirs.push(disc_path.clone()),
            StagedItem::AudioTrack {
                host_path, title, ..
            } => audio_tracks.push((host_path.clone(), title.clone())),
        }
    }

    // Build sector payloads to append starting at `hdr.toc.total_sectors`.
    let mut start_lba = hdr.toc.total_sectors;
    let mut new_sectors: Vec<[u8; RAW_SECTOR_BYTES]> = Vec::new();
    let mut next_track_num = hdr.toc.tracks.last().map(|t| t.number + 1).unwrap_or(1);

    // 1. Yellow Book ISO-9660 session if any data files or empty directories are staged.
    if !data_files.is_empty() || !empty_dirs.is_empty() {
        let iso_bytes = build_session_iso(&data_files, &empty_dirs, start_lba)?;
        let iso_sectors = iso_bytes.len().div_ceil(2048) as i32;
        for s in 0..iso_sectors as usize {
            let mut raw = [0u8; RAW_SECTOR_BYTES];
            let chunk = &iso_bytes[s * 2048..((s + 1) * 2048).min(iso_bytes.len())];
            raw[..chunk.len()].copy_from_slice(chunk);
            new_sectors.push(raw);
        }
        hdr.toc.tracks.push(TrackEntry {
            number: next_track_num,
            mode: TrackMode::Mode1_2048,
            flags: TrackFlags::default(),
            start_lba,
            pregap_lba: None,
            end_lba: start_lba + iso_sectors,
            indices: vec![IndexPoint {
                index: 1,
                lba: start_lba,
            }],
            isrc: None,
            title: Some("Data Session".into()),
            performer: None,
        });
        next_track_num += 1;
        start_lba += iso_sectors;
    }

    // 2. Red Book audio tracks from WAV files.
    for (wav_path, title) in &audio_tracks {
        let pcm = read_wav_pcm_bytes(wav_path)?;
        let sec_count = pcm.len().div_ceil(RAW_SECTOR_BYTES) as i32;
        for s in 0..sec_count as usize {
            let mut raw = [0u8; RAW_SECTOR_BYTES];
            let off = s * RAW_SECTOR_BYTES;
            let end = (off + RAW_SECTOR_BYTES).min(pcm.len());
            raw[..end - off].copy_from_slice(&pcm[off..end]);
            new_sectors.push(raw);
        }
        hdr.toc.tracks.push(TrackEntry {
            number: next_track_num,
            mode: TrackMode::Audio,
            flags: TrackFlags::default(),
            start_lba,
            pregap_lba: None,
            end_lba: start_lba + sec_count,
            indices: vec![IndexPoint {
                index: 1,
                lba: start_lba,
            }],
            isrc: None,
            title: Some(title.clone()),
            performer: None,
        });
        next_track_num += 1;
        start_lba += sec_count;
    }

    let total_to_write = new_sectors.len() as i32;
    if total_to_write > atip.free_sectors() {
        return Err(DriveError::Parse(format!(
            "Not enough free space on disc ({total_to_write} > {} free sectors)",
            atip.free_sectors()
        )));
    }

    if write_mode == OrangeWriteMode::SimulatedBurnSpeed {
        {
            let mut p = progress.lock();
            p.active = true;
            p.phase = "Writing Lead-In / PMA...".into();
            p.written_sectors = 0;
            p.total_sectors = total_to_write;
            p.buffer_fill = 1.0;
        }
        std::thread::sleep(Duration::from_millis(550));
    } else {
        let mut p = progress.lock();
        p.active = true;
        p.phase = "Writing (Unthrottled)...".into();
        p.written_sectors = 0;
        p.total_sectors = total_to_write;
        p.buffer_fill = 1.0;
    }

    let write_offset = HEADER_SIZE + (hdr.toc.total_sectors as u64) * (RAW_SECTOR_BYTES as u64);
    file.seek(SeekFrom::Start(write_offset))?;

    let sectors_per_sec = (75.0 * speed_x.clamp(1.0, atip.rated_max_speed_x as f32)).max(75.0);
    let batch = (sectors_per_sec / 20.0).round().max(4.0) as usize;

    for (idx, chunk) in new_sectors.chunks(batch).enumerate() {
        for sec in chunk {
            file.write_all(sec)?;
        }
        let done = ((idx + 1) * batch).min(new_sectors.len()) as i32;
        {
            let mut p = progress.lock();
            p.phase = if write_mode == OrangeWriteMode::SimulatedBurnSpeed {
                format!("Burning @ {speed_x:.0}x")
            } else {
                "Writing (Unthrottled)".into()
            };
            p.written_sectors = done;
            p.buffer_fill = 0.92;
        }
        if write_mode == OrangeWriteMode::SimulatedBurnSpeed {
            let sleep_ms = ((chunk.len() as f32 / sectors_per_sec) * 1000.0).max(5.0) as u64;
            std::thread::sleep(Duration::from_millis(sleep_ms));
        }
    }

    if write_mode == OrangeWriteMode::SimulatedBurnSpeed {
        progress.lock().phase = "Closing Lead-Out / TOC...".into();
        std::thread::sleep(Duration::from_millis(450));
    }

    hdr.toc.total_sectors = start_lba;
    hdr.toc.lead_out_lba = start_lba;
    if let Some(a) = hdr.toc.atip.as_mut() {
        a.used_sectors = start_lba;
        a.sessions_count = a.sessions_count.saturating_add(1);
        a.state = if finalize {
            OrangeBookState::Finalized
        } else {
            OrangeBookState::OpenSession
        };
    }

    write_header(&mut file, &hdr)?;
    file.flush()?;

    {
        let mut p = progress.lock();
        p.active = false;
        p.phase = "Idle".into();
        p.written_sectors = total_to_write;
    }

    Ok(())
}

/// Readable `DiscImage` implementation for `.reborange` Orange Book discs.
pub struct OrangeBookImage {
    toc: DiscToc,
    file: std::sync::Mutex<File>,
}

impl OrangeBookImage {
    pub fn open(path: &Path) -> Result<Self, DriveError> {
        let mut file = File::open(path)?;
        let hdr = read_header(&mut file)?;
        Ok(Self {
            toc: hdr.toc,
            file: std::sync::Mutex::new(file),
        })
    }
}

impl DiscImage for OrangeBookImage {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        if lba < 0 || lba >= self.toc.total_sectors {
            return Err(DriveError::OutOfRange(lba));
        }
        let mut f = self.file.lock().unwrap();
        let off = HEADER_SIZE + (lba as u64) * (RAW_SECTOR_BYTES as u64);
        f.seek(SeekFrom::Start(off))?;
        f.read_exact(out)?;
        Ok(())
    }

    fn read_subchannel(&self, _lba: i32, _out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        Ok(false)
    }
}

fn write_header(file: &mut File, hdr: &OrangeHeader) -> Result<(), DriveError> {
    let json = serde_json::to_vec(hdr).map_err(|e| DriveError::Parse(e.to_string()))?;
    if json.len() + 12 > HEADER_SIZE as usize {
        return Err(DriveError::Parse("Orange Book header exceeds 4096 bytes".into()));
    }
    let mut buf = vec![0u8; HEADER_SIZE as usize];
    buf[0..8].copy_from_slice(MAGIC);
    buf[8..12].copy_from_slice(&(json.len() as u32).to_le_bytes());
    buf[12..12 + json.len()].copy_from_slice(&json);
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&buf)?;
    Ok(())
}

fn read_header(file: &mut File) -> Result<OrangeHeader, DriveError> {
    let mut buf = vec![0u8; HEADER_SIZE as usize];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut buf)?;
    if &buf[0..8] != MAGIC {
        return Err(DriveError::Parse("Invalid .reborange magic header".into()));
    }
    let len = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
    if 12 + len > buf.len() {
        return Err(DriveError::Parse("Corrupt .reborange header length".into()));
    }
    serde_json::from_slice(&buf[12..12 + len]).map_err(|e| DriveError::Parse(e.to_string()))
}

fn read_wav_pcm_bytes(path: &Path) -> Result<Vec<u8>, DriveError> {
    let data = std::fs::read(path)?;
    if data.len() > 44 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        if let Some(pos) = data.windows(4).position(|w| w == b"data") {
            if pos + 8 <= data.len() {
                return Ok(data[pos + 8..].to_vec());
            }
        }
        return Ok(data[44..].to_vec());
    }
    Ok(data)
}

fn build_session_iso(
    files: &[(std::path::PathBuf, String)],
    empty_dirs: &[String],
    base_lba: i32,
) -> Result<Vec<u8>, DriveError> {
    const ISO_SEC: usize = 2048;

    #[derive(Default)]
    struct DirNode {
        name: String,
        parent_idx: usize,
        subdirs: Vec<usize>,
        files: Vec<(String, Vec<u8>, u32)>, // (iso_name, bytes, abs_lba)
        rel_lba: u32,
        sectors: u32,
    }

    let mut dirs = vec![DirNode {
        name: String::new(),
        parent_idx: 0,
        ..Default::default()
    }];

    // 1. Insert all files into the directory tree from their `/`-separated relative paths.
    for (host_path, rel_path) in files {
        let bytes = std::fs::read(host_path)?;
        let parts: Vec<&str> = rel_path
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            continue;
        }
        let mut cur_dir = 0usize;
        for &dir_seg in &parts[..parts.len() - 1] {
            let upper_dir = dir_seg.to_ascii_uppercase();
            if let Some(&existing) = dirs[cur_dir]
                .subdirs
                .iter()
                .find(|&&idx| dirs[idx].name == upper_dir)
            {
                cur_dir = existing;
            } else {
                let new_idx = dirs.len();
                dirs.push(DirNode {
                    name: upper_dir,
                    parent_idx: cur_dir,
                    ..Default::default()
                });
                dirs[cur_dir].subdirs.push(new_idx);
                cur_dir = new_idx;
            }
        }
        let fname = parts.last().unwrap().to_ascii_uppercase();
        dirs[cur_dir].files.push((fname, bytes, 0));
    }

    // Ensure empty directories are also created in the ISO-9660 tree.
    for dir_path in empty_dirs {
        let parts: Vec<&str> = dir_path
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .collect();
        let mut cur_dir = 0usize;
        for &dir_seg in &parts {
            let upper_dir = dir_seg.to_ascii_uppercase();
            if let Some(&existing) = dirs[cur_dir]
                .subdirs
                .iter()
                .find(|&&idx| dirs[idx].name == upper_dir)
            {
                cur_dir = existing;
            } else {
                let new_idx = dirs.len();
                dirs.push(DirNode {
                    name: upper_dir,
                    parent_idx: cur_dir,
                    ..Default::default()
                });
                dirs[cur_dir].subdirs.push(new_idx);
                cur_dir = new_idx;
            }
        }
    }

    // 2. Compute Path Table size & sectors (1-based directory numbers in BFS order).
    let mut bfs_order = Vec::with_capacity(dirs.len());
    let mut q = std::collections::VecDeque::new();
    q.push_back(0usize);
    while let Some(idx) = q.pop_front() {
        bfs_order.push(idx);
        for &child in &dirs[idx].subdirs {
            q.push_back(child);
        }
    }

    let mut pt_bytes_len = 0usize;
    for &idx in &bfs_order {
        let id_len = if idx == 0 { 1 } else { dirs[idx].name.len() };
        pt_bytes_len += 8 + id_len + (id_len % 2);
    }
    let pt_sectors = pt_bytes_len.div_ceil(ISO_SEC).max(1) as u32;
    let l_pt_rel_lba = 18u32;
    let m_pt_rel_lba = l_pt_rel_lba + pt_sectors;
    let mut cur_rel_lba = m_pt_rel_lba + pt_sectors;

    // 3. Assign LBAs and sector counts to every directory.
    for &idx in &bfs_order {
        let mut dpos = 34usize + 34usize; // '.' and '..'
        let mut secs = 1u32;
        for &sub_idx in &dirs[idx].subdirs {
            let nlen = dirs[sub_idx].name.len();
            let rec_len = 33 + nlen + if nlen.is_multiple_of(2) { 1 } else { 0 };
            if (dpos % ISO_SEC) + rec_len > ISO_SEC {
                dpos += ISO_SEC - (dpos % ISO_SEC);
                secs += 1;
            }
            dpos += rec_len;
        }
        for (fname, _, _) in &dirs[idx].files {
            let ident_len = fname.len() + 2; // ";1"
            let rec_len = 33 + ident_len + if ident_len.is_multiple_of(2) { 1 } else { 0 };
            if (dpos % ISO_SEC) + rec_len > ISO_SEC {
                dpos += ISO_SEC - (dpos % ISO_SEC);
                secs += 1;
            }
            dpos += rec_len;
        }
        dirs[idx].rel_lba = cur_rel_lba;
        dirs[idx].sectors = secs;
        cur_rel_lba += secs;
    }

    // 4. Assign LBAs to every file payload.
    for dir in &mut dirs {
        for (_, bytes, abs_lba) in &mut dir.files {
            *abs_lba = base_lba as u32 + cur_rel_lba;
            let secs = (bytes.len() as u32).div_ceil(ISO_SEC as u32).max(1);
            cur_rel_lba += secs;
        }
    }

    let total_secs = cur_rel_lba as usize;
    let mut iso = vec![0u8; total_secs * ISO_SEC];
    let root_abs_lba = base_lba as u32 + dirs[0].rel_lba;
    let root_byte_size = dirs[0].sectors * ISO_SEC as u32;

    // 5. PVD (sector 16) & Terminator (sector 17)
    let pvd = &mut iso[16 * ISO_SEC..17 * ISO_SEC];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    pvd[8..40].fill(b' ');
    pvd[8..16].copy_from_slice(b"CD780EMU");
    pvd[40..72].fill(b' ');
    pvd[40..51].copy_from_slice(b"ORANGE_DISC");
    write_both_u32(&mut pvd[80..88], total_secs as u32);
    write_both_u16(&mut pvd[120..124], 1);
    write_both_u16(&mut pvd[124..128], 1);
    write_both_u16(&mut pvd[128..132], ISO_SEC as u16);
    write_both_u32(&mut pvd[132..140], pt_bytes_len as u32);
    pvd[140..144].copy_from_slice(&(base_lba as u32 + l_pt_rel_lba).to_le_bytes());
    pvd[148..152].copy_from_slice(&(base_lba as u32 + m_pt_rel_lba).to_be_bytes());
    write_dir_rec(&mut pvd[156..190], root_abs_lba, root_byte_size, 0x02, &[0]);
    pvd[881] = 1;

    let term = &mut iso[17 * ISO_SEC..18 * ISO_SEC];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;

    // 6. Write L-Path Table & M-Path Table
    let mut bfs_num = vec![1u16; dirs.len()];
    for (pos, &idx) in bfs_order.iter().enumerate() {
        bfs_num[idx] = (pos + 1) as u16;
    }
    let mut l_pos = (l_pt_rel_lba as usize) * ISO_SEC;
    let mut m_pos = (m_pt_rel_lba as usize) * ISO_SEC;
    for &idx in &bfs_order {
        let abs_lba = base_lba as u32 + dirs[idx].rel_lba;
        let parent_num = bfs_num[dirs[idx].parent_idx];
        let id_bytes: &[u8] = if idx == 0 { &[0x00] } else { dirs[idx].name.as_bytes() };
        let id_len = id_bytes.len();
        let entry_len = 8 + id_len + (id_len % 2);

        iso[l_pos] = id_len as u8;
        iso[l_pos + 2..l_pos + 6].copy_from_slice(&abs_lba.to_le_bytes());
        iso[l_pos + 6..l_pos + 8].copy_from_slice(&parent_num.to_le_bytes());
        iso[l_pos + 8..l_pos + 8 + id_len].copy_from_slice(id_bytes);
        l_pos += entry_len;

        iso[m_pos] = id_len as u8;
        iso[m_pos + 2..m_pos + 6].copy_from_slice(&abs_lba.to_be_bytes());
        iso[m_pos + 6..m_pos + 8].copy_from_slice(&parent_num.to_be_bytes());
        iso[m_pos + 8..m_pos + 8 + id_len].copy_from_slice(id_bytes);
        m_pos += entry_len;
    }

    // 7. Write each directory's records and file payloads.
    for idx in 0..dirs.len() {
        let dir_start = (dirs[idx].rel_lba as usize) * ISO_SEC;
        let dir_abs = base_lba as u32 + dirs[idx].rel_lba;
        let dir_size = dirs[idx].sectors * ISO_SEC as u32;
        let p_idx = dirs[idx].parent_idx;
        let parent_abs = base_lba as u32 + dirs[p_idx].rel_lba;
        let parent_size = dirs[p_idx].sectors * ISO_SEC as u32;

        let mut dpos = dir_start;
        dpos += write_dir_rec(&mut iso[dpos..], dir_abs, dir_size, 0x02, &[0]);
        dpos += write_dir_rec(&mut iso[dpos..], parent_abs, parent_size, 0x02, &[1]);

        for &sub_idx in &dirs[idx].subdirs {
            let sub_name = dirs[sub_idx].name.as_bytes();
            let rec_len = 33 + sub_name.len() + if sub_name.len().is_multiple_of(2) { 1 } else { 0 };
            if (dpos % ISO_SEC) + rec_len > ISO_SEC {
                dpos += ISO_SEC - (dpos % ISO_SEC);
            }
            let sub_abs = base_lba as u32 + dirs[sub_idx].rel_lba;
            let sub_size = dirs[sub_idx].sectors * ISO_SEC as u32;
            dpos += write_dir_rec(&mut iso[dpos..], sub_abs, sub_size, 0x02, sub_name);
        }

        for (fname, bytes, abs_lba) in &dirs[idx].files {
            let ident = format!("{fname};1");
            let rec_len = 33 + ident.len() + if ident.len().is_multiple_of(2) { 1 } else { 0 };
            if (dpos % ISO_SEC) + rec_len > ISO_SEC {
                dpos += ISO_SEC - (dpos % ISO_SEC);
            }
            dpos += write_dir_rec(
                &mut iso[dpos..],
                *abs_lba,
                bytes.len() as u32,
                0x00,
                ident.as_bytes(),
            );
        }
    }

    for dir in &dirs {
        for (_, bytes, abs_lba) in &dir.files {
            let rel = (*abs_lba - base_lba as u32) as usize;
            let off = rel * ISO_SEC;
            iso[off..off + bytes.len()].copy_from_slice(bytes);
        }
    }

    Ok(iso)
}

fn write_both_u16(dst: &mut [u8], v: u16) {
    dst[0..2].copy_from_slice(&v.to_le_bytes());
    dst[2..4].copy_from_slice(&v.to_be_bytes());
}

fn write_both_u32(dst: &mut [u8], v: u32) {
    dst[0..4].copy_from_slice(&v.to_le_bytes());
    dst[4..8].copy_from_slice(&v.to_be_bytes());
}

fn write_dir_rec(dst: &mut [u8], lba: u32, size: u32, flags: u8, ident: &[u8]) -> usize {
    let pad = if ident.len().is_multiple_of(2) { 1 } else { 0 };
    let len = 33 + ident.len() + pad;
    dst[0] = len as u8;
    write_both_u32(&mut dst[2..10], lba);
    write_both_u32(&mut dst[10..18], size);
    dst[25] = flags;
    write_both_u16(&mut dst[28..32], 1);
    dst[32] = ident.len() as u8;
    dst[33..33 + ident.len()].copy_from_slice(ident);
    len
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iso_reader::browse_iso_root;
    use cd780emu_core::{DriveSimulator, CAPACITY_74MIN_SECTORS};

    #[test]
    fn create_burn_and_read_orange_disc() {
        let dir = std::env::temp_dir().join("cd780emu_orange_test");
        let _ = std::fs::create_dir_all(&dir);
        let disc_path = dir.join("test.reborange");
        let sample_file = dir.join("HELLO.TXT");
        std::fs::write(&sample_file, b"Hello 780Emu Orange Book!").unwrap();

        create_blank_orange_disc(&disc_path, OrangeBookMediaType::CdRw, CAPACITY_74MIN_SECTORS, 24).unwrap();
        let staged = vec![StagedItem::DataFile {
            host_path: sample_file,
            disc_name: "SUBDIR/NESTED/HELLO.TXT".into(),
            size_bytes: 25,
        }];
        let prog = Arc::new(Mutex::new(BurnProgress::default()));
        burn_staged_items(&disc_path, &staged, OrangeWriteMode::UnthrottledStorage, 24.0, true, prog).unwrap();

        let img = Arc::new(OrangeBookImage::open(&disc_path).unwrap());
        assert_eq!(img.toc().tracks.len(), 1);
        assert_eq!(img.toc().atip.as_ref().unwrap().state, OrangeBookState::Finalized);

        let mut sim = DriveSimulator::new();
        sim.settings.realistic_mechanics = false;
        sim.load_disc(img, "test.reborange");
        let root_entries = browse_iso_root(&mut sim);
        assert!(root_entries.iter().any(|f| f.is_dir && f.name == "SUBDIR"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
