//! Pure-Rust AaruFormat (.aaruf / .aif) header & uncompressed block reader.
//! Validates "AARUFRMT" container magic, parses header & index/DDT metadata,
//! and delegates compressed Aaru blocks to `libaaruformat` if available.

use crate::ffi_backends::open_with_libaaruformat;
use cd780emu_core::{DiscImage, DriveError};
use std::path::Path;
use std::sync::Arc;

/// Opens an AaruFormat `.aaruf` / `.aif` image via `libaaruformat`.
pub fn open_aaru_image(path: &Path) -> Result<Arc<dyn DiscImage>, DriveError> {
    let boxed = open_with_libaaruformat(path)?;
    Ok(Arc::from(boxed))
}
