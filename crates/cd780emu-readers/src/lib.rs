//! `cd780emu-readers` — Pure-Rust disc image & physical optical drive readers.
//! Supports CUE/BIN/SUB, CCD/IMG/SUB, TOC/BIN, CHD, MDS/MDF/MDX, B5T/B6T, NRG, CDI, CIF, C2D,
//! and AaruFormat in pure Rust, plus optional runtime FFI for GNU libcdio / libaaruformat / libMirage.

pub mod aaruf;
pub mod b5t;
pub mod ccd_img;
pub mod cdi;
pub mod chd_reader;
pub mod cif_c2d;
pub mod cue_bin;
pub mod ffi_backends;
pub mod iso_reader;
pub mod mds;
pub mod nrg;
pub mod orange_book;
pub mod redumper_raw;
pub mod toc_bin;

pub use ffi_backends::{enumerate_physical_drives, BackendCapabilities, LibCdioDrive};
use cd780emu_core::{DiscImage, DriveError};
use std::path::Path;
use std::sync::Arc;

/// Opens a disc image file by extension using 780Emu's pure-Rust readers.
pub fn open_disc_image(path: &Path) -> Result<Arc<dyn DiscImage>, DriveError> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "cue" => Ok(Arc::new(cue_bin::CueBinImage::open(path)?)),
        "ccd" => Ok(Arc::new(ccd_img::CcdImage::open(path)?)),
        "toc" => {
            // Distinguish CDRDAO text `.toc` from Redumper binary `.toc` (or companion `.scram`/`.fulltoc`).
            if path.with_extension("scram").exists() || path.with_extension("fulltoc").exists() {
                Ok(Arc::new(redumper_raw::RedumperRawImage::open(path)?))
            } else {
                Ok(Arc::new(toc_bin::TocBinImage::open(path)?))
            }
        }
        "fulltoc" | "scram" | "subcode" | "state" => {
            Ok(Arc::new(redumper_raw::RedumperRawImage::open(path)?))
        }
        "chd" => Ok(Arc::new(chd_reader::ChdImage::open(path)?)),
        "mds" | "mdx" => Ok(Arc::new(mds::MdsImage::open(path)?)),
        "mdf" => Ok(Arc::new(mds::MdsImage::open(&path.with_extension("mds"))?)),
        "b5t" | "b5i" | "b6t" | "b6i" => Ok(Arc::new(b5t::BlindWriteImage::open(path)?)),
        "nrg" => Ok(Arc::new(nrg::NrgImage::open(path)?)),
        "cdi" => Ok(Arc::new(cdi::CdiImage::open(path)?)),
        "cif" => Ok(Arc::new(cif_c2d::CifC2dImage::open_cif(path)?)),
        "c2d" => Ok(Arc::new(cif_c2d::CifC2dImage::open_c2d(path)?)),
        "aaruf" | "aif" => Ok(Arc::new(aaruf::AaruImage::open(path)?)),
        "iso" => Ok(Arc::new(iso_reader::IsoImage::open(path)?)),
        "reborange" => Ok(Arc::new(orange_book::OrangeBookImage::open(path)?)),
        other => Err(DriveError::Parse(format!(
            "Unsupported disc image extension '.{other}'"
        ))),
    }
}

/// Opens a physical optical drive via `GNU libcdio`.
pub fn open_physical_drive(device: &str) -> Result<Arc<dyn DiscImage>, DriveError> {
    Ok(Arc::new(LibCdioDrive::open(device)?))
}
