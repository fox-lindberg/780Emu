//! `cd780emu-vdrive` — Cross-platform OS virtual optical/disc drive bridges for macOS, Linux, and Windows.
//!
//! - **macOS**: Mounts data/mixed-mode tracks as a Finder volume via `hdiutil attach` / `detach`
//!   (true `/dev/diskN` Redbook CD-DA requires a signed Apple DriverKit `IOCDBlockStorageDevice` dext).
//! - **Linux**: Detects `VHBA` (`/dev/vhba_ctl` for full CDEmu SCSI/MMC optical emulation) and falls
//!   back to `udisksctl` / `losetup` loop mounting for data tracks.
//! - **Windows**: Uses `WinCDEmu` (`batchmnt`), `ImDisk`, or built-in PowerShell `Mount-DiskImage`
//!   to expose a drive letter (`D:\`, `E:\`, ...).

pub mod iso9660;
pub mod linux;
pub mod macos;
pub mod windows;

use cd780emu_core::{DiscImage, DiscToc, TrackMode, RAW_SECTOR_BYTES};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VDriveError {
    #[error("No disc or data track loaded to mount")]
    NoMountableTrack,
    #[error("Unsupported or unavailable driver on this OS: {0}")]
    Unavailable(String),
    #[error("OS mount command failed: {0}")]
    CommandFailed(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Current OS virtual drive status.
#[derive(Debug, Clone, Default)]
pub struct VDriveStatus {
    pub backend_name: String,
    pub driver_detected: bool,
    pub mounted: bool,
    pub mount_point: Option<String>,
    pub note: String,
}

/// Exports either the first Mode 1/2 data track (if present) or an ISO-9660 Audio CD
/// image containing lossless `TRACKnn.WAV` files for audio-only Redbook discs.
pub fn export_mountable_iso(
    toc: &DiscToc,
    image: &dyn DiscImage,
    dest_iso: &Path,
) -> Result<(), VDriveError> {
    match export_data_track_iso(toc, image, dest_iso) {
        Ok(_) => Ok(()),
        Err(VDriveError::NoMountableTrack) => iso9660::export_audio_cd_iso(toc, image, dest_iso),
        Err(e) => Err(e),
    }
}

/// Extracts the first data track (Mode 1 / Mode 2) from `image` as a standard 2048-byte/sector
/// `.iso` image at `dest_iso`, suitable for OS loop/hdiutil/Mount-DiskImage mounting.
pub fn export_data_track_iso(
    toc: &DiscToc,
    image: &dyn DiscImage,
    dest_iso: &Path,
) -> Result<usize, VDriveError> {
    let data_track = toc
        .tracks
        .iter()
        .find(|t| !t.mode.is_audio())
        .ok_or(VDriveError::NoMountableTrack)?;

    let start = data_track.start_lba;
    let end = data_track.end_lba;
    if end <= start {
        return Err(VDriveError::NoMountableTrack);
    }

    let user_offset = match data_track.mode {
        TrackMode::Mode1_2048 => 0usize,
        TrackMode::Mode1_2352 => 16usize,
        TrackMode::Mode2_2352 | TrackMode::Mode2Form1 => 24usize,
        TrackMode::Mode2_2336 | TrackMode::Mode2Form2 => 8usize,
        _ => 0usize,
    };

    let file = File::create(dest_iso)?;
    let mut writer = BufWriter::new(file);
    let mut raw = [0u8; RAW_SECTOR_BYTES];
    let mut count = 0usize;

    // For multisession/CD-Extra discs where `start > 0`, keep absolute LBA alignment in the ISO
    // and mirror the session's Volume Descriptors (start+16..) into LBA 16.. so OS mounters find CD001.
    if start > 0 {
        use std::io::{Seek, SeekFrom};
        // Mirror up to 16 volume descriptor sectors from `start + 16` into `16..32`.
        writer.seek(SeekFrom::Start(16 * 2048))?;
        for vd in 0..16 {
            let lba = start + 16 + vd;
            if lba >= end {
                break;
            }
            if image.read_sector(lba, &mut raw).is_err() {
                raw.fill(0);
            }
            let slice = &raw[user_offset..user_offset + 2048];
            writer.write_all(slice)?;
            if slice[0] == 255 && &slice[1..6] == b"CD001" {
                break;
            }
        }
        writer.seek(SeekFrom::Start((start as u64) * 2048))?;
    }

    for lba in start..end {
        if image.read_sector(lba, &mut raw).is_err() {
            raw.fill(0);
        }
        writer.write_all(&raw[user_offset..user_offset + 2048])?;
        count += 1;
    }
    writer.flush()?;
    Ok(count)
}

/// Platform-agnostic virtual drive controller.
pub struct VirtualDriveManager {
    #[cfg(target_os = "macos")]
    inner: macos::MacOsVDrive,
    #[cfg(target_os = "linux")]
    inner: linux::LinuxVDrive,
    #[cfg(target_os = "windows")]
    inner: windows::WindowsVDrive,
}

impl Default for VirtualDriveManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualDriveManager {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            inner: macos::MacOsVDrive::new(),
            #[cfg(target_os = "linux")]
            inner: linux::LinuxVDrive::new(),
            #[cfg(target_os = "windows")]
            inner: windows::WindowsVDrive::new(),
        }
    }

    pub fn status(&self) -> VDriveStatus {
        self.inner.status()
    }

    pub fn mount(
        &mut self,
        toc: &DiscToc,
        image: &dyn DiscImage,
        source_path: Option<&Path>,
    ) -> Result<String, VDriveError> {
        self.inner.mount(toc, image, source_path)
    }

    pub fn unmount(&mut self) -> Result<(), VDriveError> {
        self.inner.unmount()
    }
}

impl Drop for VirtualDriveManager {
    fn drop(&mut self) {
        let _ = self.unmount();
    }
}
