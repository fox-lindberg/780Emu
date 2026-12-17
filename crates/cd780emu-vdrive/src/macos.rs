//! macOS virtual disc drive bridge (`hdiutil attach` + `mount_cd9660` fallback).
//! Mounts Mode 1 / Mode 2 data tracks or Audio CD WAV ISOs into Finder / `/Volumes`.

use crate::{export_mountable_iso, VDriveError, VDriveStatus};
use cd780emu_core::{DiscImage, DiscToc};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct MacOsVDrive {
    mounted_dev: Option<String>,
    mount_point: Option<String>,
    custom_mnt_dir: Option<PathBuf>,
    temp_iso: Option<PathBuf>,
}

impl MacOsVDrive {
    pub fn new() -> Self {
        Self {
            mounted_dev: None,
            mount_point: None,
            custom_mnt_dir: None,
            temp_iso: None,
        }
    }

    pub fn status(&self) -> VDriveStatus {
        VDriveStatus {
            backend_name: "macOS hdiutil / cd9660".into(),
            driver_detected: true,
            mounted: self.mounted_dev.is_some(),
            mount_point: self.mount_point.clone(),
            note: "Mounts ISO-9660 data tracks & Audio CD WAV ISOs into Finder.".into(),
        }
    }

    pub fn mount(
        &mut self,
        toc: &DiscToc,
        image: &dyn DiscImage,
        _source_path: Option<&Path>,
    ) -> Result<String, VDriveError> {
        let _ = self.unmount();

        let iso_path = std::env::temp_dir().join("cd780emu_virtual_disc.iso");
        export_mountable_iso(toc, image, &iso_path)?;

        // Try standard hdiutil attach first.
        let out = Command::new("hdiutil")
            .args([
                "attach",
                "-readonly",
                "-noverify",
                "-imagekey",
                "diskimage-class=CRawDiskImage",
            ])
            .arg(&iso_path)
            .output()?;

        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut dev_node: Option<String> = None;
            let mut vol_path: Option<String> = None;

            for line in stdout.lines() {
                let cols: Vec<&str> = line.split('\t').map(|s| s.trim()).collect();
                if dev_node.is_none() && !cols.is_empty() && cols[0].starts_with("/dev/") {
                    dev_node = Some(cols[0].to_string());
                }
                if let Some(last) = cols.last() {
                    if last.starts_with("/Volumes/") {
                        vol_path = Some(last.to_string());
                    }
                }
            }

            let display = vol_path
                .clone()
                .or_else(|| dev_node.clone())
                .unwrap_or_else(|| "Mounted".into());
            if let Some(vp) = &vol_path {
                let _ = Command::new("open").arg(vp).spawn();
            }
            self.mounted_dev = dev_node;
            self.mount_point = Some(display.clone());
            self.temp_iso = Some(iso_path);
            return Ok(display);
        }

        // Fallback: attach raw block device with -nomount, then mount directly via mount_cd9660.
        let raw_out = Command::new("hdiutil")
            .args([
                "attach",
                "-nomount",
                "-readonly",
                "-noverify",
                "-imagekey",
                "diskimage-class=CRawDiskImage",
            ])
            .arg(&iso_path)
            .output()?;

        if !raw_out.status.success() {
            let err = String::from_utf8_lossy(&raw_out.stderr).trim().to_string();
            let _ = std::fs::remove_file(&iso_path);
            return Err(VDriveError::CommandFailed(err));
        }

        let dev_node = String::from_utf8_lossy(&raw_out.stdout)
            .split_whitespace()
            .find(|s| s.starts_with("/dev/"))
            .map(|s| s.to_string())
            .ok_or_else(|| VDriveError::CommandFailed("No /dev/disk node returned".into()))?;

        let mnt_dir = std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("780Emu_Disc"))
            .unwrap_or_else(|| std::env::temp_dir().join("780Emu_Disc"));
        let _ = std::fs::create_dir_all(&mnt_dir);

        let mnt_out = Command::new("mount_cd9660")
            .args(["-o", "ro", &dev_node])
            .arg(&mnt_dir)
            .output()?;

        if !mnt_out.status.success() {
            let _ = Command::new("hdiutil").args(["detach", &dev_node]).output();
            let _ = std::fs::remove_file(&iso_path);
            let err = String::from_utf8_lossy(&mnt_out.stderr).trim().to_string();
            return Err(VDriveError::CommandFailed(err));
        }

        // Open the mounted directory in Finder since /var/folders temp mounts are hidden from Desktop.
        let _ = Command::new("open").arg(&mnt_dir).spawn();
        let display = mnt_dir.display().to_string();
        self.mounted_dev = Some(dev_node);
        self.mount_point = Some(display.clone());
        self.custom_mnt_dir = Some(mnt_dir);
        self.temp_iso = Some(iso_path);
        Ok(display)
    }

    pub fn unmount(&mut self) -> Result<(), VDriveError> {
        if let Some(dir) = self.custom_mnt_dir.take() {
            let _ = Command::new("umount").arg(&dir).output();
            let _ = std::fs::remove_dir(&dir);
        }
        if let Some(dev) = self.mounted_dev.take() {
            let _ = Command::new("hdiutil").args(["detach", &dev]).output();
        }
        self.mount_point = None;
        if let Some(iso) = self.temp_iso.take() {
            let _ = std::fs::remove_file(iso);
        }
        Ok(())
    }
}
