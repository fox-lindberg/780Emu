//! Minimal pure-Rust ISO-9660 image builder for audio-only Redbook CDs.
//! Exposes each audio track as a lossless 44.1 kHz 16-bit stereo `TRACKnn.WAV` file
//! so audio-only CDs can be mounted in macOS Finder, Linux, and Windows Explorer.

use crate::VDriveError;
use cd780emu_core::{DiscImage, DiscToc, RAW_SECTOR_BYTES, REDBOOK_SAMPLE_RATE};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

const ISO_SECTOR: usize = 2048;

/// Exports all audio tracks from `drive` into a valid ISO-9660 image containing `TRACKnn.WAV` files.
pub fn export_audio_cd_iso(
    toc: &DiscToc,
    image: &dyn DiscImage,
    dest_iso: &Path,
) -> Result<(), VDriveError> {

    let audio_tracks: Vec<_> = toc.tracks.iter().filter(|t| t.mode.is_audio()).cloned().collect();
    if audio_tracks.is_empty() {
        return Err(VDriveError::NoMountableTrack);
    }

    // Pre-calculate each WAV file's byte size and starting ISO LBA.
    // Layout:
    //   0..16  : System Area (zeros)
    //   16     : Primary Volume Descriptor
    //   17     : Volume Descriptor Set Terminator
    //   18     : L-Path Table
    //   19     : M-Path Table
    //   20..22 : Root Directory (2 sectors = 4096 bytes, fits ~85 entries)
    const DIR_START_LBA: u32 = 20;
    const DIR_SECTORS: u32 = 2;

    struct IsoTrackFile {
        name: String,
        track_start_lba: i32,
        track_end_lba: i32,
        pcm_bytes: u32,
        wav_bytes: u32,
        iso_lba: u32,
        iso_sectors: u32,
    }

    let mut files = Vec::with_capacity(audio_tracks.len());
    let mut cur_iso_lba = DIR_START_LBA + DIR_SECTORS;

    for trk in &audio_tracks {
        let sector_count = (trk.end_lba - trk.start_lba).max(0) as u32;
        let pcm_bytes = sector_count.saturating_mul(RAW_SECTOR_BYTES as u32);
        let wav_bytes = 44u32.saturating_add(pcm_bytes);
        let iso_sectors = wav_bytes.div_ceil(ISO_SECTOR as u32);
        files.push(IsoTrackFile {
            name: format!("TRACK{:02}.WAV", trk.number),
            track_start_lba: trk.start_lba,
            track_end_lba: trk.end_lba,
            pcm_bytes,
            wav_bytes,
            iso_lba: cur_iso_lba,
            iso_sectors,
        });
        cur_iso_lba += iso_sectors;
    }

    let total_iso_sectors = cur_iso_lba;
    let out_file = File::create(dest_iso)?;
    let mut w = BufWriter::new(out_file);

    // 1. System Area (sectors 0..16)
    let zero_sector = [0u8; ISO_SECTOR];
    for _ in 0..16 {
        w.write_all(&zero_sector)?;
    }

    // 2. Primary Volume Descriptor (sector 16)
    let mut pvd = [0u8; ISO_SECTOR];
    pvd[0] = 1; // Primary Volume Descriptor
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1; // Version
    fill_ascii(&mut pvd[8..40], "780Emu");
    fill_ascii(&mut pvd[40..72], "REBOOK_AUDIO_CD");
    write_both_u32(&mut pvd[80..88], total_iso_sectors);
    write_both_u16(&mut pvd[120..124], 1); // Volume set size
    write_both_u16(&mut pvd[124..128], 1); // Volume seq num
    write_both_u16(&mut pvd[128..132], ISO_SECTOR as u16);
    write_both_u32(&mut pvd[132..140], 10); // Path table size
    pvd[140..144].copy_from_slice(&18u32.to_le_bytes()); // L-Path table LBA
    pvd[148..152].copy_from_slice(&19u32.to_be_bytes()); // M-Path table LBA
    // Root directory record (34 bytes at offset 156)
    write_dir_record(
        &mut pvd[156..190],
        DIR_START_LBA,
        DIR_SECTORS * ISO_SECTOR as u32,
        0x02,
        &[0x00],
    );
    pvd[881] = 1; // File structure version
    w.write_all(&pvd)?;

    // 3. Volume Descriptor Set Terminator (sector 17)
    let mut term = [0u8; ISO_SECTOR];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;
    w.write_all(&term)?;

    // 4. L-Path Table (sector 18) & M-Path Table (sector 19)
    let mut lpath = [0u8; ISO_SECTOR];
    lpath[0] = 1;
    lpath[2..6].copy_from_slice(&DIR_START_LBA.to_le_bytes());
    lpath[6..8].copy_from_slice(&1u16.to_le_bytes());
    w.write_all(&lpath)?;

    let mut mpath = [0u8; ISO_SECTOR];
    mpath[0] = 1;
    mpath[2..6].copy_from_slice(&DIR_START_LBA.to_be_bytes());
    mpath[6..8].copy_from_slice(&1u16.to_be_bytes());
    w.write_all(&mpath)?;

    // 5. Root Directory (sectors 20..22)
    let mut dir_buf = vec![0u8; (DIR_SECTORS as usize) * ISO_SECTOR];
    let mut dpos = 0usize;
    dpos += write_dir_record(
        &mut dir_buf[dpos..],
        DIR_START_LBA,
        DIR_SECTORS * ISO_SECTOR as u32,
        0x02,
        &[0x00],
    );
    dpos += write_dir_record(
        &mut dir_buf[dpos..],
        DIR_START_LBA,
        DIR_SECTORS * ISO_SECTOR as u32,
        0x02,
        &[0x01],
    );

    for f in &files {
        let ident = format!("{};1", f.name);
        let rec_len = 33 + ident.len() + if ident.len().is_multiple_of(2) { 1 } else { 0 };
        // Ensure a directory record never crosses a 2048-byte sector boundary.
        let sector_rem = ISO_SECTOR - (dpos % ISO_SECTOR);
        if rec_len > sector_rem {
            dpos += sector_rem;
        }
        if dpos + rec_len <= dir_buf.len() {
            dpos += write_dir_record(
                &mut dir_buf[dpos..],
                f.iso_lba,
                f.wav_bytes,
                0x00,
                ident.as_bytes(),
            );
        }
    }
    w.write_all(&dir_buf)?;

    // 6. Audio Track WAV payloads
    let mut raw = [0u8; RAW_SECTOR_BYTES];
    for f in &files {
        let wav_hdr = build_wav_header(f.pcm_bytes);
        w.write_all(&wav_hdr)?;
        let mut written = 44usize;
        for lba in f.track_start_lba..f.track_end_lba {
            if image.read_sector(lba, &mut raw).is_err() {
                raw.fill(0);
            }
            w.write_all(&raw)?;
            written += RAW_SECTOR_BYTES;
        }
        let pad = (f.iso_sectors as usize * ISO_SECTOR).saturating_sub(written);
        if pad > 0 {
            w.write_all(&vec![0u8; pad])?;
        }
    }

    w.flush()?;
    Ok(())
}

fn build_wav_header(pcm_bytes: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36u32.saturating_add(pcm_bytes)).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&2u16.to_le_bytes()); // Stereo
    h[24..28].copy_from_slice(&REDBOOK_SAMPLE_RATE.to_le_bytes());
    h[28..32].copy_from_slice(&(REDBOOK_SAMPLE_RATE * 4).to_le_bytes());
    h[32..34].copy_from_slice(&4u16.to_le_bytes()); // Block align
    h[34..36].copy_from_slice(&16u16.to_le_bytes()); // Bits per sample
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&pcm_bytes.to_le_bytes());
    h
}

fn fill_ascii(dst: &mut [u8], text: &str) {
    dst.fill(b' ');
    let bytes = text.as_bytes();
    let len = bytes.len().min(dst.len());
    dst[..len].copy_from_slice(&bytes[..len]);
}

fn write_both_u16(dst: &mut [u8], v: u16) {
    dst[0..2].copy_from_slice(&v.to_le_bytes());
    dst[2..4].copy_from_slice(&v.to_be_bytes());
}

fn write_both_u32(dst: &mut [u8], v: u32) {
    dst[0..4].copy_from_slice(&v.to_le_bytes());
    dst[4..8].copy_from_slice(&v.to_be_bytes());
}

fn write_dir_record(dst: &mut [u8], lba: u32, size: u32, flags: u8, ident: &[u8]) -> usize {
    let pad = if ident.len().is_multiple_of(2) { 1 } else { 0 };
    let rec_len = 33 + ident.len() + pad;
    dst[0] = rec_len as u8;
    write_both_u32(&mut dst[2..10], lba);
    write_both_u32(&mut dst[10..18], size);
    dst[25] = flags;
    write_both_u16(&mut dst[28..32], 1);
    dst[32] = ident.len() as u8;
    dst[33..33 + ident.len()].copy_from_slice(ident);
    rec_len
}
