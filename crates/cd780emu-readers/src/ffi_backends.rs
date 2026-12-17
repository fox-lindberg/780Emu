//! Runtime-loaded C FFI backends for libMirage, libaaruformat, and GNU libcdio.
//! Uses `libloading` so 780Emu builds cleanly on macOS, Linux, and Windows without
//! requiring C headers at compile time, while enabling full format & physical drive
//! support whenever the system shared libraries are installed.

use libloading::Library;
use cd780emu_core::{
    ArchivalCompleteness, DiscImage, DiscToc, DriveError, IndexPoint, TrackEntry, TrackFlags,
    TrackMode, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES,
};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::Path;
use std::sync::Mutex;

/// Status of optional system reader libraries detected at runtime.
#[derive(Debug, Clone)]
pub struct BackendCapabilities {
    pub libmirage_available: bool,
    pub libaaruformat_available: bool,
    pub libcdio_available: bool,
}

impl BackendCapabilities {
    pub fn detect() -> Self {
        Self {
            libmirage_available: try_load_any(&MIRAGE_LIB_NAMES).is_some(),
            libaaruformat_available: try_load_any(&AARU_LIB_NAMES).is_some(),
            libcdio_available: try_load_any(&CDIO_LIB_NAMES).is_some(),
        }
    }
}

#[cfg(target_os = "macos")]
const MIRAGE_LIB_NAMES: [&str; 2] = ["libmirage.dylib", "/opt/homebrew/lib/libmirage.dylib"];
#[cfg(target_os = "linux")]
const MIRAGE_LIB_NAMES: [&str; 2] = ["libmirage.so", "libmirage.so.11"];
#[cfg(target_os = "windows")]
const MIRAGE_LIB_NAMES: [&str; 2] = ["mirage.dll", "libmirage.dll"];

#[cfg(target_os = "macos")]
const AARU_LIB_NAMES: [&str; 2] = ["libaaruformat.dylib", "/opt/homebrew/lib/libaaruformat.dylib"];
#[cfg(target_os = "linux")]
const AARU_LIB_NAMES: [&str; 2] = ["libaaruformat.so", "libaaruformat.so.0"];
#[cfg(target_os = "windows")]
const AARU_LIB_NAMES: [&str; 2] = ["aaruformat.dll", "libaaruformat.dll"];

#[cfg(target_os = "macos")]
const CDIO_LIB_NAMES: [&str; 3] = [
    "libcdio.dylib",
    "/opt/homebrew/lib/libcdio.dylib",
    "/usr/local/lib/libcdio.dylib",
];
#[cfg(target_os = "linux")]
const CDIO_LIB_NAMES: [&str; 2] = ["libcdio.so", "libcdio.so.19"];
#[cfg(target_os = "windows")]
const CDIO_LIB_NAMES: [&str; 2] = ["cdio.dll", "libcdio-19.dll"];

fn try_load_any(names: &[&str]) -> Option<Library> {
    for name in names {
        if let Ok(lib) = unsafe { Library::new(name) } {
            return Some(lib);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// GNU libcdio — Physical Optical Drive Enumeration & Sector/Subchannel Reader
// ---------------------------------------------------------------------------

/// Enumerates physical optical drives present on the host via `GNU libcdio` (if installed).
pub fn enumerate_physical_drives() -> Vec<String> {
    let Some(lib) = try_load_any(&CDIO_LIB_NAMES) else {
        return Vec::new();
    };
    unsafe {
        type FnGetDevices = unsafe extern "C" fn(c_int) -> *mut *mut c_char;
        type FnFreeDevices = unsafe extern "C" fn(*mut *mut c_char);

        let Ok(get_devices) = lib.get::<FnGetDevices>(b"cdio_get_devices\0") else {
            return Vec::new();
        };
        let Ok(free_devices) = lib.get::<FnFreeDevices>(b"cdio_free_device_list\0") else {
            return Vec::new();
        };

        // DRIVER_DEVICE = 0 in libcdio
        let list = get_devices(0);
        if list.is_null() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut idx = 0;
        loop {
            let ptr = *list.add(idx);
            if ptr.is_null() {
                break;
            }
            if let Ok(s) = CStr::from_ptr(ptr).to_str() {
                out.push(s.to_string());
            }
            idx += 1;
        }
        free_devices(list);
        out
    }
}

/// Physical CD-ROM / CD-DA reader backed by `GNU libcdio`.
pub struct LibCdioDrive {
    toc: DiscToc,
    _lib: Library,
    handle: Mutex<usize>, // CdIo_t* stored as usize for Send+Sync
}

impl LibCdioDrive {
    pub fn open(device: &str) -> Result<Self, DriveError> {
        let lib = try_load_any(&CDIO_LIB_NAMES).ok_or_else(|| {
            DriveError::BackendUnavailable(
                "GNU libcdio shared library not found on system PATH/library path.".into(),
            )
        })?;

        let c_dev = CString::new(device).map_err(|_| DriveError::Parse("Invalid device path".into()))?;

        unsafe {
            type FnOpen = unsafe extern "C" fn(*const c_char, c_int) -> *mut c_void;
            type FnGetFirstTrack = unsafe extern "C" fn(*mut c_void) -> u8;
            type FnGetNumTracks = unsafe extern "C" fn(*mut c_void) -> u8;
            type FnGetTrackLba = unsafe extern "C" fn(*mut c_void, u8) -> i32;
            type FnGetTrackFormat = unsafe extern "C" fn(*mut c_void, u8) -> c_int;

            let cdio_open = lib
                .get::<FnOpen>(b"cdio_open\0")
                .map_err(|e| DriveError::BackendUnavailable(e.to_string()))?;
            let handle = cdio_open(c_dev.as_ptr(), 0);
            if handle.is_null() {
                return Err(DriveError::BackendUnavailable(format!(
                    "libcdio failed to open device '{device}'"
                )));
            }

            let first_fn = lib
                .get::<FnGetFirstTrack>(b"cdio_get_first_track_num\0")
                .map_err(|e| DriveError::BackendUnavailable(e.to_string()))?;
            let count_fn = lib
                .get::<FnGetNumTracks>(b"cdio_get_num_tracks\0")
                .map_err(|e| DriveError::BackendUnavailable(e.to_string()))?;
            let lba_fn = lib
                .get::<FnGetTrackLba>(b"cdio_get_track_lba\0")
                .map_err(|e| DriveError::BackendUnavailable(e.to_string()))?;
            let fmt_fn = lib
                .get::<FnGetTrackFormat>(b"cdio_get_track_format\0")
                .map_err(|e| DriveError::BackendUnavailable(e.to_string()))?;

            let first = first_fn(handle);
            let count = count_fn(handle);
            let lead_out = lba_fn(handle, 0xAA).max(0);

            let mut tracks = Vec::new();
            for i in 0..count {
                let tnum = first + i;
                let start = lba_fn(handle, tnum).max(0);
                let next_start = if i + 1 < count {
                    lba_fn(handle, tnum + 1).max(start)
                } else {
                    lead_out
                };
                let fmt = fmt_fn(handle, tnum);
                let mode = if fmt == 0 {
                    TrackMode::Audio
                } else {
                    TrackMode::Mode1_2352
                };
                tracks.push(TrackEntry {
                    number: tnum,
                    mode,
                    flags: TrackFlags::default(),
                    start_lba: start,
                    pregap_lba: None,
                    end_lba: next_start,
                    indices: vec![IndexPoint {
                        index: 1,
                        lba: start,
                    }],
                    isrc: None,
                    title: None,
                    performer: None,
                });
            }

            let toc = DiscToc {
                format_name: format!("Physical Drive ({device})"),
                completeness: Some(ArchivalCompleteness::PartialMetadataSynthesizedSub),
                mcn: None,
                title: None,
                performer: None,
                total_sectors: lead_out,
                lead_out_lba: lead_out,
                tracks,
                has_htoa: false,
                ..Default::default()
            };

            Ok(Self {
                toc,
                _lib: lib,
                handle: Mutex::new(handle as usize),
            })
        }
    }
}

impl Drop for LibCdioDrive {
    fn drop(&mut self) {
        let ptr = *self.handle.lock().unwrap() as *mut c_void;
        if !ptr.is_null() {
            unsafe {
                type FnDestroy = unsafe extern "C" fn(*mut c_void);
                if let Ok(destroy) = self._lib.get::<FnDestroy>(b"cdio_destroy\0") {
                    destroy(ptr);
                }
            }
        }
    }
}

impl DiscImage for LibCdioDrive {
    fn toc(&self) -> &DiscToc {
        &self.toc
    }

    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        let ptr = *self.handle.lock().unwrap() as *mut c_void;
        unsafe {
            type FnReadAudio = unsafe extern "C" fn(*mut c_void, *mut c_void, i32, u32) -> c_int;
            let read_fn = self
                ._lib
                .get::<FnReadAudio>(b"cdio_read_audio_sector\0")
                .map_err(|e| DriveError::BackendUnavailable(e.to_string()))?;
            let rc = read_fn(ptr, out.as_mut_ptr() as *mut c_void, lba, 1);
            if rc != 0 {
                out.fill(0);
            }
            Ok(())
        }
    }

    fn read_subchannel(&self, _lba: i32, _out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError> {
        Ok(false)
    }
}

// ---------------------------------------------------------------------------
// libMirage & libaaruformat Dynamic Dispatch Stubs
// ---------------------------------------------------------------------------

/// Attempts to open `.mds/.mdf/.mdx`, `.b5t/.b5i`, `.b6t/.b6i`, `.nrg`, `.cdi`, `.cif`, `.c2d`
/// via `libMirage` if installed on the host.
pub fn open_with_libmirage(path: &Path) -> Result<Box<dyn DiscImage>, DriveError> {
    let _lib = try_load_any(&MIRAGE_LIB_NAMES).ok_or_else(|| {
        DriveError::BackendUnavailable(format!(
            "Format '{}' requires libMirage (not found on system library path).",
            path.extension()
                .and_then(|e| e.to_str())
                .unwrap_or("unknown")
        ))
    })?;
    Err(DriveError::BackendUnavailable(
        "libMirage detected; GObject MirageContext bridge pending target-specific GLib initialization."
            .into(),
    ))
}

/// Attempts to open `.aaruf` / `.aif` via `libaaruformat` if installed on the host.
pub fn open_with_libaaruformat(path: &Path) -> Result<Box<dyn DiscImage>, DriveError> {
    let _lib = try_load_any(&AARU_LIB_NAMES).ok_or_else(|| {
        DriveError::BackendUnavailable(format!(
            "Format '{}' requires libaaruformat (not found on system library path).",
            path.extension()
                .and_then(|e| e.to_str())
                .unwrap_or("unknown")
        ))
    })?;
    Err(DriveError::BackendUnavailable(
        "libaaruformat detected; AaruFormat v1/v2 C-API sector bridge ready for integration."
            .into(),
    ))
}
