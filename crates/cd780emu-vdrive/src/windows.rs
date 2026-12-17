//! Windows virtual optical drive bridge.
//! Supports WinCDEmu (`batchmnt.exe`) for full CUE/CCD/MDS/NRG mounting and falls back
//! to built-in Windows PowerShell `Mount-DiskImage` / `Dismount-DiskImage` for data tracks.

use crate::{export_mountable_iso, VDriveError, VDriveStatus};
use cd780emu_core::{DiscImage, DiscToc};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct WindowsVDrive {
    mounted_iso: Option<PathBuf>,
    mounted_wincdemu: Option<PathBuf>,
    mount_point: Option<String>,
}

impl WindowsVDrive {
    pub fn new() -> Self {
        Self {
            mounted_iso: None,
            mounted_wincdemu: None,
            mount_point: None,
        }
    }

    fn has_wincdemu() -> bool {
        Command::new("batchmnt")
            .arg("/?")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn status(&self) -> VDriveStatus {
        let wincdemu = Self::has_wincdemu();
        VDriveStatus {
            backend_name: if wincdemu {
                "Windows WinCDEmu (batchmnt)".into()
            } else {
                "Windows Mount-DiskImage (ISO)".into()
            },
            driver_detected: true,
            mounted: self.mount_point.is_some(),
            mount_point: self.mount_point.clone(),
            note: if wincdemu {
                "WinCDEmu detected — supports full multi-track optical mounting.".into()
            } else {
                "Uses built-in Windows Mount-DiskImage for Mode 1/2 data tracks (install WinCDEmu for full CD-DA).".into()
            },
        }
    }

    pub fn mount(
        &mut self,
        toc: &DiscToc,
        image: &dyn DiscImage,
        source_path: Option<&Path>,
    ) -> Result<String, VDriveError> {
        let _ = self.unmount();

        if Self::has_wincdemu() {
            if let Some(src) = source_path {
                let out = Command::new("batchmnt").arg(src).output()?;
                if out.status.success() {
                    self.mounted_wincdemu = Some(src.to_path_buf());
                    self.mount_point = Some("WinCDEmu Virtual Drive".into());
                    return Ok("WinCDEmu Virtual Drive".into());
                }
            }
        }

        let iso_path = std::env::temp_dir().join("cd780emu_virtual_disc.iso");
        export_mountable_iso(toc, image, &iso_path)?;

        let script = format!(
            "$img = Mount-DiskImage -ImagePath '{}' -PassThru; ($img | Get-Volume).DriveLetter",
            iso_path.display()
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let _ = std::fs::remove_file(&iso_path);
            return Err(VDriveError::CommandFailed(err));
        }

        let letter = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let display = if letter.is_empty() {
            "Mounted Virtual Drive".into()
        } else {
            format!("{letter}:\\")
        };
        self.mounted_iso = Some(iso_path);
        self.mount_point = Some(display.clone());
        Ok(display)
    }

    pub fn unmount(&mut self) -> Result<(), VDriveError> {
        if let Some(src) = self.mounted_wincdemu.take() {
            let _ = Command::new("batchmnt").arg("/unmount").arg(src).output();
        }
        if let Some(iso) = self.mounted_iso.take() {
            let script = format!("Dismount-DiskImage -ImagePath '{}'", iso.display());
            let _ = Command::new("powershell")
                .args(["-NoProfile", "-Command", &script])
                .output();
            let _ = std::fs::remove_file(iso);
        }
        self.mount_point = None;
        Ok(())
    }
}
