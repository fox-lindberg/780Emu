//! Linux virtual optical drive bridge.
//! Prefers CDEmu (`cdemu` + `/dev/vhba_ctl` kernel module) for full Redbook CD-DA + data SCSI
//! emulation, with `udisksctl loop-setup` fallback for data tracks.

use crate::{export_mountable_iso, VDriveError, VDriveStatus};
use cd780emu_core::{DiscImage, DiscToc};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct LinuxVDrive {
    mounted_loop: Option<String>,
    mount_point: Option<String>,
    used_cdemu: bool,
    temp_iso: Option<PathBuf>,
}

impl LinuxVDrive {
    pub fn new() -> Self {
        Self {
            mounted_loop: None,
            mount_point: None,
            used_cdemu: false,
            temp_iso: None,
        }
    }

    fn has_vhba() -> bool {
        Path::new("/dev/vhba_ctl").exists()
    }

    fn has_cdemu() -> bool {
        Command::new("cdemu")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn status(&self) -> VDriveStatus {
        let vhba = Self::has_vhba();
        let cdemu = Self::has_cdemu();
        VDriveStatus {
            backend_name: if vhba && cdemu {
                "Linux CDEmu + VHBA (/dev/srN)".into()
            } else {
                "Linux udisksctl Loop Mount".into()
            },
            driver_detected: vhba || true,
            mounted: self.mount_point.is_some(),
            mount_point: self.mount_point.clone(),
            note: if vhba && cdemu {
                "VHBA kernel module detected — full CD-DA & data emulation via cdemu.".into()
            } else {
                "Install vhba-dkms + cdemu-daemon for full /dev/srN CD-DA; using loop mount for data tracks.".into()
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

        // If VHBA + cdemu are installed and we have the original image path, load directly into CDEmu slot 0.
        if Self::has_vhba() && Self::has_cdemu() {
            if let Some(src) = source_path {
                let out = Command::new("cdemu").args(["load", "0"]).arg(src).output()?;
                if out.status.success() {
                    self.used_cdemu = true;
                    self.mount_point = Some("/dev/sr0 (CDEmu slot 0)".into());
                    return Ok("/dev/sr0 (CDEmu slot 0)".into());
                }
            }
        }

        // Fallback: extract data track ISO and mount via udisksctl loop-setup.
        let iso_path = std::env::temp_dir().join("cd780emu_virtual_disc.iso");
        export_mountable_iso(toc, image, &iso_path)?;

        let out = Command::new("udisksctl")
            .args(["loop-setup", "-r", "-f"])
            .arg(&iso_path)
            .output()?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let _ = std::fs::remove_file(&iso_path);
            return Err(VDriveError::CommandFailed(err));
        }

        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let dev = stdout
            .split_whitespace()
            .find(|w| w.starts_with("/dev/loop"))
            .map(|w| w.trim_end_matches('.').to_string());

        self.mounted_loop = dev.clone();
        self.temp_iso = Some(iso_path);
        let display = dev.unwrap_or(stdout);
        self.mount_point = Some(display.clone());
        Ok(display)
    }

    pub fn unmount(&mut self) -> Result<(), VDriveError> {
        if self.used_cdemu {
            let _ = Command::new("cdemu").args(["unload", "0"]).output();
            self.used_cdemu = false;
        }
        if let Some(dev) = self.mounted_loop.take() {
            let _ = Command::new("udisksctl")
                .args(["loop-delete", "-b", &dev])
                .output();
        }
        self.mount_point = None;
        if let Some(iso) = self.temp_iso.take() {
            let _ = std::fs::remove_file(iso);
        }
        Ok(())
    }
}
