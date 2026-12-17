//! Core Redbook CD-DA Drive Simulator.
//! Manages disc loading, Hotswap (TOC preservation), transport state, 1x/instant mechanics,
//! data-track PCM playback, de-emphasis, pregap/HTOA handling, and live subchannel updates.

use crate::books::{AtipMetadata, DiscBookType, OrangeBookState};
use crate::cdg::CdgDecoder;
use crate::dsp::{sector_to_pcm_f32, DeEmphasisFilter};
use crate::msf::{Msf, RAW_SECTOR_BYTES, SUBCHANNEL_BYTES};
use crate::subchannel::{decode_q_channel, synthesize_q_channel, SubchannelQ, deinterleave_pw};
use crate::toc::DiscToc;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use thiserror::Error;

/// Errors produced by disc readers or drive operations.
#[derive(Debug, Error)]
pub enum DriveError {
    #[error("No disc inserted")]
    NoDisc,
    #[error("Sector LBA {0} out of range")]
    OutOfRange(i32),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Format parse error: {0}")]
    Parse(String),
    #[error("Backend unavailable: {0}")]
    BackendUnavailable(String),
}

/// Health status of a read CD sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SectorHealth {
    Ok,
    Unreadable,
}

/// Abstract backing source for a CD image or physical optical drive.
pub trait DiscImage: Send + Sync {
    /// Returns the parsed Table of Contents and metadata.
    fn toc(&self) -> &DiscToc;

    /// Reads 2352-byte raw main channel data for `lba`.
    fn read_sector(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError>;

    /// Reads 2352-byte raw main channel data and reports whether the sector is healthy or damaged.
    fn read_sector_checked(
        &self,
        lba: i32,
        out: &mut [u8; RAW_SECTOR_BYTES],
    ) -> Result<SectorHealth, DriveError> {
        self.read_sector(lba, out)?;
        Ok(SectorHealth::Ok)
    }

    /// Reads 96-byte raw P–W subchannel for `lba` if available (returns `Ok(false)` if absent).
    fn read_subchannel(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Result<bool, DriveError>;
}

/// De-emphasis filter mode toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeEmphasisMode {
    Auto,
    ForceOn,
    ForceOff,
}

/// Disc sector buffering strategy in RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BufferMode {
    /// Minimal buffering — reads sectors directly from the backing image on demand.
    Direct,
    /// Small-chunk lookahead — keeps a sliding window of sectors ahead of the playhead in RAM.
    ChunkedLookahead,
    /// Full-disc RAM cache — loads the entire disc (main + subchannels) into RAM.
    FullRam,
}

/// Audio behavior when `speed_multiplier != 1.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HighSpeedAudioMode {
    Mute,
    Scrub,
    EspBurst,
    PitchShifted,
}

/// User-configurable drive toggles & simulation parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveSettings {
    /// When true, loading a new disc preserves the previously loaded TOC/metadata.
    pub hotswap_preserve_toc: bool,
    /// When true, Mode 1 / Mode 2 data tracks are muted instead of played as raw PCM.
    pub mute_data_tracks: bool,
    /// When true, Index 00 pregaps and HTOA are played instead of skipped.
    pub play_pregaps: bool,
    /// De-emphasis filter mode (Auto from Q-subchannel/FLAGS PRE, Force On, Force Off).
    pub de_emphasis: DeEmphasisMode,
    /// Simulate realistic 1x spin-up & seek latency vs instant seek.
    pub realistic_mechanics: bool,
    /// Master output volume (0.0..=1.0).
    pub volume: f32,
    /// Disc sector RAM buffering strategy.
    pub buffer_mode: BufferMode,
    /// Drive speed multiplier (1.0 = 75 sectors/sec, up to 52.0x).
    pub speed_multiplier: f32,
    /// Audio behavior when speed_multiplier != 1.0.
    pub high_speed_audio: HighSpeedAudioMode,
    /// Optional manual spindle RPM override (None = automatic CLV/CAV scaling).
    pub manual_rpm_override: Option<f32>,
    /// Whether to recover speed cap back toward `speed_multiplier` after clean sectors.
    pub auto_recover_speed: bool,
    /// When true, acts like a legacy CD-DA player that rejects blank/unfinalized Orange Book discs.
    pub legacy_cdda_only: bool,
}

impl Default for DriveSettings {
    fn default() -> Self {
        Self {
            hotswap_preserve_toc: false,
            mute_data_tracks: true,
            play_pregaps: true,
            de_emphasis: DeEmphasisMode::Auto,
            realistic_mechanics: true,
            volume: 0.85,
            buffer_mode: BufferMode::ChunkedLookahead,
            speed_multiplier: 1.0,
            high_speed_audio: HighSpeedAudioMode::Mute,
            manual_rpm_override: None,
            auto_recover_speed: false,
            legacy_cdda_only: false,
        }
    }
}

/// Maximum Redbook CD sector count (~99:59:74 MSF). Images larger than this are rejected as DVD/foreign.
pub const MAX_CD_SECTORS: i32 = 450_000;

/// Current mechanical/playback state of the simulated drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriveState {
    Standby,
    Stopped,
    ReadingToc,
    ForeignDiscReject,
    SpinningUp,
    Locking,
    Playing,
    Paused,
    Seeking,
    SeekingRecovery,
    Error,
}

impl DriveState {
    pub fn label(self) -> &'static str {
        match self {
            DriveState::Standby => "STANDBY",
            DriveState::Stopped => "STOPPED",
            DriveState::ReadingToc => "READ_TOC",
            DriveState::ForeignDiscReject => "FOCUS HUNT (ERR)",
            DriveState::SpinningUp => "SPINNING_UP",
            DriveState::Locking => "LOCKING",
            DriveState::Playing => "PLAYING",
            DriveState::Paused => "PAUSED",
            DriveState::Seeking => "SEEKING",
            DriveState::SeekingRecovery => "SEEKING_RECOVERY",
            DriveState::Error => "ERR / NO DISC",
        }
    }
}

/// Snapshot of live drive telemetry for UI and IPC queries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveTelemetry {
    pub state: DriveState,
    pub hotswapped: bool,
    pub current_lba: i32,
    pub abs_msf: Msf,
    pub track: u8,
    pub index: u8,
    pub rel_msf: Msf,
    pub in_pregap: bool,
    pub is_data_track: bool,
    pub de_emphasis_active: bool,
    pub sub_q: Option<SubchannelQ>,
    pub has_raw_subchannel: bool,
    pub spin_rpm: f32,
    pub consecutive_bad_sectors: u32,
    pub total_bad_sectors: u32,
    pub status_detail: Option<String>,
    pub effective_speed_x: f32,
    pub active_speed_cap: f32,
    pub esp_fill_seconds: f32,
    pub book_type: DiscBookType,
    pub atip: Option<AtipMetadata>,
}

/// In-memory sector & subchannel cache supporting Direct, ChunkedLookahead, and FullRam modes.
#[derive(Default)]
struct RamSectorCache {
    base_lba: i32,
    sector_count: usize,
    main_data: Vec<u8>,
    sub_data: Option<Vec<u8>>,
}

impl RamSectorCache {
    const CHUNK_SECTORS: usize = 256;

    fn clear(&mut self) {
        self.base_lba = 0;
        self.sector_count = 0;
        self.main_data.clear();
        self.main_data.shrink_to_fit();
        self.sub_data = None;
    }

    fn bytes_used(&self) -> usize {
        self.main_data.len() + self.sub_data.as_ref().map(|v| v.len()).unwrap_or(0)
    }

    fn get_main(&self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> bool {
        if lba < self.base_lba {
            return false;
        }
        let idx = (lba - self.base_lba) as usize;
        if idx >= self.sector_count {
            return false;
        }
        let off = idx * RAW_SECTOR_BYTES;
        out.copy_from_slice(&self.main_data[off..off + RAW_SECTOR_BYTES]);
        true
    }

    fn get_sub(&self, lba: i32, out: &mut [u8; SUBCHANNEL_BYTES]) -> Option<bool> {
        if lba < self.base_lba {
            return None;
        }
        let idx = (lba - self.base_lba) as usize;
        if idx >= self.sector_count {
            return None;
        }
        let Some(sub) = &self.sub_data else {
            return Some(false);
        };
        let off = idx * SUBCHANNEL_BYTES;
        out.copy_from_slice(&sub[off..off + SUBCHANNEL_BYTES]);
        Some(true)
    }

    fn populate(&mut self, backing: &dyn DiscImage, start_lba: i32, count: usize) {
        let total = backing.toc().total_sectors.max(0);
        if start_lba < 0 || start_lba >= total || count == 0 {
            self.clear();
            return;
        }
        let actual = count.min((total - start_lba) as usize);
        self.base_lba = start_lba;
        self.sector_count = actual;
        self.main_data.resize(actual * RAW_SECTOR_BYTES, 0);

        // Probe first sector to check if raw subchannels exist on this disc.
        let mut probe_sub = [0u8; SUBCHANNEL_BYTES];
        let has_sub = backing.read_subchannel(start_lba, &mut probe_sub).unwrap_or(false);
        if has_sub {
            self.sub_data = Some(vec![0u8; actual * SUBCHANNEL_BYTES]);
        } else {
            self.sub_data = None;
        }

        let mut sec_buf = [0u8; RAW_SECTOR_BYTES];
        let mut sub_buf = [0u8; SUBCHANNEL_BYTES];
        for i in 0..actual {
            let lba = start_lba + i as i32;
            if backing.read_sector(lba, &mut sec_buf).is_ok() {
                let off = i * RAW_SECTOR_BYTES;
                self.main_data[off..off + RAW_SECTOR_BYTES].copy_from_slice(&sec_buf);
            }
            if let Some(sub_vec) = &mut self.sub_data {
                if backing.read_subchannel(lba, &mut sub_buf).unwrap_or(false) {
                    let off = i * SUBCHANNEL_BYTES;
                    sub_vec[off..off + SUBCHANNEL_BYTES].copy_from_slice(&sub_buf);
                }
            }
        }
    }
}

/// Stateful Redbook CD-DA drive simulator.
pub struct DriveSimulator {
    /// The TOC exposed to the player/IPC (preserved across hotswap when enabled).
    pub active_toc: Option<DiscToc>,
    /// The underlying sector/subchannel source (swapped on hotswap).
    backing: Option<Arc<dyn DiscImage>>,
    cache: RamSectorCache,
    pub settings: DriveSettings,
    pub state: DriveState,
    pub hotswapped: bool,
    pub current_lba: i32,
    pub last_sub_q: Option<SubchannelQ>,
    pub has_raw_subchannel: bool,
    pub cdg: CdgDecoder,
    pub logs: VecDeque<String>,
    seek_countdown_sectors: u32,
    lock_countdown_sectors: u32,
    toc_hunt_countdown: u32,
    foreign_reject_countdown: u32,
    toc_valid_pending: bool,
    current_rpm: f32,
    target_rpm: f32,
    speed_accum: f32,
    active_speed_cap: f32,
    clean_streak_sectors: u32,
    scrub_slice_rem: u32,
    esp_buffer: VecDeque<f32>,
    esp_refilling: bool,
    deemph_filter: DeEmphasisFilter,
    pcm_scratch: Vec<f32>,
    last_clean_pcm: Vec<f32>,
    last_clean_sample: (f32, f32),
    pub consecutive_bad_sectors: u32,
    pub total_bad_sectors: u32,
    pub fault_lbas: HashSet<i32>,
    pub status_detail: Option<String>,
}

impl Default for DriveSimulator {
    fn default() -> Self {
        Self::new()
    }
}

impl DriveSimulator {
    pub fn new() -> Self {
        let mut logs = VecDeque::with_capacity(256);
        logs.push_back("780Emu Drive Simulator initialized (STANDBY).".to_string());
        Self {
            active_toc: None,
            backing: None,
            cache: RamSectorCache::default(),
            settings: DriveSettings::default(),
            state: DriveState::Standby,
            hotswapped: false,
            current_lba: 0,
            last_sub_q: None,
            has_raw_subchannel: false,
            cdg: CdgDecoder::new(),
            logs,
            seek_countdown_sectors: 0,
            lock_countdown_sectors: 0,
            toc_hunt_countdown: 0,
            foreign_reject_countdown: 0,
            toc_valid_pending: false,
            current_rpm: 0.0,
            target_rpm: 0.0,
            speed_accum: 0.0,
            active_speed_cap: 1.0,
            clean_streak_sectors: 0,
            scrub_slice_rem: 0,
            esp_buffer: VecDeque::with_capacity(44100 * 2 * 10),
            esp_refilling: true,
            deemph_filter: DeEmphasisFilter::default(),
            pcm_scratch: Vec::with_capacity(588 * 2),
            last_clean_pcm: vec![0.0; 588 * 2],
            last_clean_sample: (0.0, 0.0),
            consecutive_bad_sectors: 0,
            total_bad_sectors: 0,
            fault_lbas: HashSet::new(),
            status_detail: None,
        }
    }

    /// Marks `[start_lba .. start_lba + count)` as unreadable for scratch/damage testing.
    pub fn inject_fault_range(&mut self, start_lba: i32, count: i32) {
        for lba in start_lba..start_lba.saturating_add(count) {
            self.fault_lbas.insert(lba);
        }
        self.push_log(format!(
            "FAULT INJECTED: Marked {count} sector(s) unreadable starting at LBA {start_lba}."
        ));
    }

    /// Clears all debug/test sector faults.
    pub fn clear_faults(&mut self) {
        self.fault_lbas.clear();
        self.consecutive_bad_sectors = 0;
        self.status_detail = None;
        self.push_log("FAULTS CLEARED: All test sector faults removed.");
    }

    pub fn push_log(&mut self, msg: impl Into<String>) {
        if self.logs.len() >= 500 {
            self.logs.pop_front();
        }
        self.logs.push_back(msg.into());
    }

    /// Changes the RAM buffering strategy and immediately updates the sector cache.
    pub fn set_buffer_mode(&mut self, mode: BufferMode) {
        if self.settings.buffer_mode == mode {
            return;
        }
        self.settings.buffer_mode = mode;
        self.rebuild_cache_for_current_lba();
        let mb = self.cache.bytes_used() as f64 / (1024.0 * 1024.0);
        match mode {
            BufferMode::Direct => self.push_log("BUFFER: Switched to Direct (no RAM pre-buffering)."),
            BufferMode::ChunkedLookahead => {
                self.push_log(format!("BUFFER: Small-chunk lookahead ({:.2} MB in RAM).", mb));
            }
            BufferMode::FullRam => {
                self.push_log(format!("BUFFER: Pre-loaded full disc into RAM ({:.2} MB).", mb));
            }
        }
    }

    /// Returns a cloned `(DiscToc, Arc<dyn DiscImage>)` so background tasks (e.g. virtual drive
    /// ISO export) can read sectors without holding the `DriveSimulator` mutex.
    pub fn backing_clone(&self) -> Option<(DiscToc, Arc<dyn DiscImage>)> {
        let toc = self.active_toc.clone()?;
        let backing = self.backing.clone()?;
        Some((toc, backing))
    }

    /// Returns the number of bytes currently held in the RAM sector cache.
    pub fn cache_bytes_used(&self) -> usize {
        self.cache.bytes_used()
    }

    fn rebuild_cache_for_current_lba(&mut self) {
        let Some(backing) = self.backing.as_ref() else {
            self.cache.clear();
            return;
        };
        match self.settings.buffer_mode {
            BufferMode::Direct => self.cache.clear(),
            BufferMode::ChunkedLookahead => {
                let start = self.current_lba.max(0);
                self.cache.populate(backing.as_ref(), start, RamSectorCache::CHUNK_SECTORS);
            }
            BufferMode::FullRam => {
                let total = backing.toc().total_sectors.max(0) as usize;
                self.cache.populate(backing.as_ref(), 0, total);
            }
        }
    }

    /// Loads a disc image. If `settings.hotswap_preserve_toc` is true and a disc is already
    /// loaded, preserves `active_toc` while swapping `backing` (real drive hotswap behavior).
    pub fn load_disc(&mut self, image: Arc<dyn DiscImage>, label: &str) {
        let new_toc = image.toc().clone();
        if self.settings.hotswap_preserve_toc && self.active_toc.is_some() {
            self.backing = Some(image);
            self.hotswapped = true;
            self.deemph_filter.reset();
            self.cdg.reset();
            self.rebuild_cache_for_current_lba();
            self.push_log(format!(
                "HOTSWAP: Swapped sector source to '{label}' while preserving previous TOC ({} tracks).",
                self.active_toc.as_ref().map(|t| t.tracks.len()).unwrap_or(0)
            ));
            return;
        }

        // Check Redbook CD limits & UDF/DVD descriptors before READ_TOC.
        if let Some(reason) = detect_foreign_or_dvd(image.as_ref(), &new_toc) {
            self.active_toc = None;
            self.backing = None;
            self.cache.clear();
            self.hotswapped = false;
            self.consecutive_bad_sectors = 0;
            self.total_bad_sectors = 0;
            self.deemph_filter.reset();
            self.cdg.reset();
            if self.settings.realistic_mechanics {
                self.state = DriveState::ForeignDiscReject;
                self.foreign_reject_countdown = 45; // ~0.6s spin-up + focus hunt before spin-down
                self.target_rpm = 420.0;
                self.status_detail = Some(reason.clone());
            } else {
                self.state = DriveState::Error;
                self.current_rpm = 0.0;
                self.target_rpm = 0.0;
                self.status_detail = Some(reason.clone());
            }
            self.push_log(format!("FOREIGN DISC: Rejected '{label}' — {reason}"));
            return;
        }

        let is_blank_or_open_orange = new_toc
            .atip
            .as_ref()
            .map(|a| a.state != OrangeBookState::Finalized)
            .unwrap_or(false);
        let toc_ok = if is_blank_or_open_orange {
            !self.settings.legacy_cdda_only
        } else {
            !new_toc.tracks.is_empty() && new_toc.total_sectors > 0 && new_toc.lead_out_lba > 0
        };

        self.active_toc = Some(new_toc.clone());
        self.backing = Some(image);
        self.hotswapped = false;
        self.consecutive_bad_sectors = 0;
        self.total_bad_sectors = 0;
        self.last_clean_pcm.fill(0.0);
        self.last_clean_sample = (0.0, 0.0);
        self.current_lba = new_toc
            .tracks
            .first()
            .map(|t| if self.settings.play_pregaps { t.first_lba() } else { t.start_lba })
            .unwrap_or(0);
        self.deemph_filter.reset();
        self.cdg.reset();
        self.target_rpm = target_clv_rpm(self.current_lba, new_toc.total_sectors);

        if self.settings.realistic_mechanics {
            self.state = DriveState::ReadingToc;
            self.toc_hunt_countdown = 12;
            self.toc_valid_pending = toc_ok;
            self.status_detail = Some("Reading Lead-In / TOC...".into());
        } else if !toc_ok {
            self.active_toc = None;
            self.backing = None;
            self.state = DriveState::Error;
            self.current_rpm = 0.0;
            self.target_rpm = 0.0;
            self.status_detail = Some("ERR: Unreadable or invalid Lead-In / TOC".into());
            self.push_log(format!("TOC ERROR: '{label}' failed lead-in validation (NO DISC / ERR)."));
            return;
        } else {
            self.state = DriveState::Paused;
            self.current_rpm = self.target_rpm;
            self.status_detail = None;
        }

        if toc_ok {
            self.rebuild_cache_for_current_lba();
            self.refresh_subchannel();
            self.push_log(format!(
                "LOADED: '{label}' [{}] — {} tracks, {} sectors ({}).",
                new_toc.format_name,
                new_toc.tracks.len(),
                new_toc.total_sectors,
                Msf::from_frames(new_toc.total_sectors)
            ));
        }
    }

    pub fn eject(&mut self) {
        self.active_toc = None;
        self.backing = None;
        self.cache.clear();
        self.hotswapped = false;
        self.state = DriveState::Standby;
        self.target_rpm = 0.0;
        if !self.settings.realistic_mechanics {
            self.current_rpm = 0.0;
        }
        self.current_lba = 0;
        self.last_sub_q = None;
        self.has_raw_subchannel = false;
        self.consecutive_bad_sectors = 0;
        self.total_bad_sectors = 0;
        self.status_detail = None;
        self.deemph_filter.reset();
        self.cdg.reset();
        self.push_log("EJECTED: Drive tray opened, metadata cleared.");
    }

    pub fn play(&mut self) {
        let Some(toc) = &self.active_toc else { return };
        if self.state == DriveState::Error || self.state == DriveState::ForeignDiscReject {
            return;
        }
        self.target_rpm = target_clv_rpm(self.current_lba, toc.total_sectors);
        if matches!(
            self.state,
            DriveState::Standby | DriveState::Stopped | DriveState::Paused
        ) {
            if self.settings.realistic_mechanics {
                if self.state == DriveState::Paused
                    && (self.current_rpm - self.target_rpm).abs() <= self.target_rpm * 0.10
                {
                    // PAUSE kept spindle spinning — resume nearly instantaneously.
                    self.state = DriveState::Locking;
                    self.lock_countdown_sectors = 3;
                } else {
                    // Ramp from current_rpm (including mid-coast after STOP) up to target_rpm.
                    self.state = DriveState::SpinningUp;
                }
            } else {
                self.current_rpm = self.target_rpm;
                self.state = DriveState::Playing;
            }
        }
    }

    pub fn pause(&mut self) {
        if matches!(
            self.state,
            DriveState::Playing
                | DriveState::SpinningUp
                | DriveState::Locking
                | DriveState::Seeking
                | DriveState::SeekingRecovery
        ) {
            // Keep spindle spinning at target_rpm for instant resume.
            self.state = DriveState::Paused;
        }
    }

    pub fn stop(&mut self) {
        if let Some(toc) = &self.active_toc {
            self.current_lba = toc
                .tracks
                .first()
                .map(|t| if self.settings.play_pregaps { t.first_lba() } else { t.start_lba })
                .unwrap_or(0);
            self.state = DriveState::Stopped;
            self.target_rpm = 0.0;
            if !self.settings.realistic_mechanics {
                self.current_rpm = 0.0;
            }
            self.deemph_filter.reset();
            self.refresh_subchannel();
        }
    }

    pub fn seek_lba(&mut self, lba: i32) {
        let Some(toc) = &self.active_toc else { return };
        let clamped = lba.clamp(0, (toc.total_sectors - 1).max(0));
        let delta = (clamped - self.current_lba).abs();
        self.current_lba = clamped;
        self.target_rpm = target_clv_rpm(self.current_lba, toc.total_sectors);
        self.deemph_filter.reset();
        self.refresh_subchannel();

        if self.settings.realistic_mechanics && delta > 75 && self.state == DriveState::Playing {
            self.state = DriveState::Seeking;
            self.seek_countdown_sectors = ((delta as f32 / 15000.0) * 15.0).clamp(4.0, 35.0) as u32;
        } else if !self.settings.realistic_mechanics {
            self.current_rpm = self.target_rpm;
        }
    }

    pub fn jump_track(&mut self, delta: i32) {
        let Some(toc) = &self.active_toc else { return };
        if toc.tracks.is_empty() {
            return;
        }
        let (cur_track, _, _) = toc.locate_lba(self.current_lba);
        let cur_idx = toc.tracks.iter().position(|t| t.number == cur_track).unwrap_or(0) as i32;
        let next_idx = (cur_idx + delta).clamp(0, toc.tracks.len() as i32 - 1) as usize;
        let target = &toc.tracks[next_idx];
        let target_lba = if self.settings.play_pregaps {
            target.first_lba()
        } else {
            target.start_lba
        };
        self.seek_lba(target_lba);
    }

    /// Reads a raw 2352-byte sector and checks sector health (fault list + container health + sub-Q CRC).
    pub fn read_raw_sector_checked(
        &mut self,
        lba: i32,
        out: &mut [u8; RAW_SECTOR_BYTES],
    ) -> Result<SectorHealth, DriveError> {
        if self.fault_lbas.contains(&lba) {
            return Ok(SectorHealth::Unreadable);
        }
        let backing = self.backing.as_ref().ok_or(DriveError::NoDisc)?;
        if lba < 0 || lba >= backing.toc().total_sectors {
            out.fill(0);
            return Ok(SectorHealth::Ok);
        }
        if self.cache.get_main(lba, out) {
            return Ok(SectorHealth::Ok);
        }
        if self.settings.buffer_mode == BufferMode::ChunkedLookahead {
            self.cache.populate(backing.as_ref(), lba, RamSectorCache::CHUNK_SECTORS);
            if self.cache.get_main(lba, out) {
                return Ok(SectorHealth::Ok);
            }
        }
        backing.read_sector_checked(lba, out)
    }

    /// Reads a raw 2352-byte sector from RAM cache or backing disc (clamped/zeroed if shorter).
    pub fn read_raw_sector(&mut self, lba: i32, out: &mut [u8; RAW_SECTOR_BYTES]) -> Result<(), DriveError> {
        let _ = self.read_raw_sector_checked(lba, out)?;
        Ok(())
    }

    /// Advances the drive by 1 sector (588 stereo frames = 1176 f32 samples at 44.1 kHz)
    /// and appends the resulting audio samples into `out_pcm`.
    /// All bad-sector concealment, muting, and recovery seeking happen here before the resampler.
    pub fn step_sector_audio(&mut self, out_pcm: &mut Vec<f32>) {
        self.step_spindle_rpm();

        match self.state {
            DriveState::Standby | DriveState::Stopped | DriveState::Paused | DriveState::Error => {
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                return;
            }
            DriveState::ForeignDiscReject => {
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                if self.foreign_reject_countdown > 0 {
                    self.foreign_reject_countdown -= 1;
                    if self.foreign_reject_countdown == 18 {
                        // Focus hunt failed — begin spinning down.
                        self.target_rpm = 0.0;
                    }
                    return;
                }
                self.target_rpm = 0.0;
                self.state = DriveState::Error;
                return;
            }
            DriveState::ReadingToc => {
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                if self.toc_hunt_countdown > 0 {
                    self.toc_hunt_countdown -= 1;
                    return;
                }
                if self.toc_valid_pending {
                    self.state = DriveState::Paused;
                    self.status_detail = None;
                } else {
                    self.active_toc = None;
                    self.backing = None;
                    self.target_rpm = 0.0;
                    self.state = DriveState::Error;
                    self.status_detail = Some("ERR: Unreadable Lead-In / TOC".into());
                    self.push_log("TOC ERROR: Lead-in focus hunt failed (NO DISC / ERR).");
                }
                return;
            }
            DriveState::SpinningUp => {
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                let tol = (self.target_rpm * 0.08).max(15.0);
                if !self.settings.realistic_mechanics || (self.current_rpm - self.target_rpm).abs() <= tol {
                    self.state = DriveState::Locking;
                    self.lock_countdown_sectors = 20; // ~266ms focus/tracking settle
                }
                return;
            }
            DriveState::Locking => {
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                if self.lock_countdown_sectors > 0 {
                    self.lock_countdown_sectors -= 1;
                    return;
                }
                self.state = DriveState::Playing;
            }
            DriveState::Seeking => {
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                let tol = (self.target_rpm * 0.08).max(15.0);
                if self.seek_countdown_sectors > 0 {
                    self.seek_countdown_sectors -= 1;
                    return;
                }
                if (self.current_rpm - self.target_rpm).abs() > tol {
                    return;
                }
                self.state = DriveState::Locking;
                self.lock_countdown_sectors = 12; // ~160ms re-lock after seek
                return;
            }
            DriveState::SeekingRecovery => {
                // Keep audio muted continuously while stepping forward to find clean Q-subchannel.
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                let Some(toc) = self.active_toc.clone() else {
                    self.state = DriveState::Standby;
                    return;
                };
                let step = if self.consecutive_bad_sectors > 30 { 25 } else { 10 };
                self.current_lba += step;
                if self.current_lba >= toc.lead_out_lba {
                    self.stop();
                    return;
                }
                self.refresh_subchannel();
                let q_ok = !self.has_raw_subchannel
                    || self.last_sub_q.map(|q| q.crc_valid).unwrap_or(true);
                let fault_ok = !self.fault_lbas.contains(&self.current_lba);
                if q_ok && fault_ok {
                    self.consecutive_bad_sectors = 0;
                    self.state = DriveState::Playing;
                    self.status_detail = None;
                    self.deemph_filter.reset();
                    self.push_log(format!(
                        "RECOVERY: Resumed clean playback at LBA {}.",
                        self.current_lba
                    ));
                } else {
                    self.consecutive_bad_sectors = self.consecutive_bad_sectors.saturating_add(1);
                }
                return;
            }
            DriveState::Playing => {}
        }

        let Some(toc) = self.active_toc.clone() else {
            self.state = DriveState::Standby;
            out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
            return;
        };

        if self.current_lba >= toc.lead_out_lba {
            self.stop();
            out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
            return;
        }

        // Skip Index 00 pregap if play_pregaps is disabled.
        if !self.settings.play_pregaps {
            if let Some(track) = toc.track_at_lba(self.current_lba) {
                if self.current_lba < track.start_lba {
                    self.current_lba = track.start_lba;
                }
            }
        }

        self.refresh_subchannel();

        let toc_is_data = toc
            .track_at_lba(self.current_lba)
            .map(|t| !t.mode.is_audio())
            .unwrap_or(false);
        let subq_is_data = self.last_sub_q.map(|q| q.is_data()).unwrap_or(false);
        let is_data = toc_is_data || subq_is_data;

        let desired_cap = self.settings.speed_multiplier.clamp(0.1, 52.0);
        if self.active_speed_cap > desired_cap {
            self.active_speed_cap = desired_cap;
        }
        if (desired_cap - 1.0).abs() <= 0.01 && self.active_speed_cap < 1.01 {
            self.active_speed_cap = desired_cap;
        }

        // ESP / Anti-Shock Burst mode: read ahead at 4x into RAM buffer, then coast spindle to 0 RPM.
        if !is_data && self.settings.high_speed_audio == HighSpeedAudioMode::EspBurst {
            const ESP_HIGH: usize = 44100 * 2 * 8;
            const ESP_LOW: usize = 44100 * 2 * 2;
            if self.esp_buffer.len() <= ESP_LOW {
                self.esp_refilling = true;
            }
            if self.esp_refilling {
                self.target_rpm = self.settings.manual_rpm_override.unwrap_or(200.0 * 4.0);
                for _ in 0..4 {
                    if self.current_lba >= toc.lead_out_lba || self.esp_buffer.len() >= ESP_HIGH {
                        break;
                    }
                    let mut sector = [0u8; RAW_SECTOR_BYTES];
                    let _ = self.read_raw_sector(self.current_lba, &mut sector);
                    sector_to_pcm_f32(&sector, &mut self.pcm_scratch, self.settings.volume);
                    if self.is_de_emphasis_active(&toc) {
                        self.deemph_filter.process_interleaved(&mut self.pcm_scratch);
                    }
                    self.esp_buffer.extend(self.pcm_scratch.iter().copied());
                    self.current_lba += 1;
                }
                if self.esp_buffer.len() >= ESP_HIGH || self.current_lba >= toc.lead_out_lba {
                    self.esp_refilling = false;
                    self.target_rpm = self.settings.manual_rpm_override.unwrap_or(0.0);
                }
            } else {
                self.target_rpm = self.settings.manual_rpm_override.unwrap_or(0.0);
            }

            for _ in 0..(588 * 2) {
                out_pcm.push(self.esp_buffer.pop_front().unwrap_or(0.0));
            }
            return;
        }

        let eff_spd = self.compute_effective_speed(&toc);
        if self.active_speed_cap > 1.01 || (eff_spd - 1.0).abs() > 0.05 {
            self.speed_accum += eff_spd.clamp(0.1, 52.0);
            let advance = self.speed_accum.floor() as i32;
            self.speed_accum -= advance as f32;

            if is_data {
                self.consecutive_bad_sectors = 0;
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                self.current_lba = (self.current_lba + advance).min(toc.lead_out_lba);
            } else {
                // Check sector health for automatic CAV downshifting on errors.
                let mut sector = [0u8; RAW_SECTOR_BYTES];
                let health_res = self.read_raw_sector_checked(self.current_lba, &mut sector);
                let subq_bad = self.has_raw_subchannel
                    && self.last_sub_q.map(|q| !q.crc_valid).unwrap_or(false);
                let is_bad = matches!(health_res, Ok(SectorHealth::Unreadable) | Err(_)) || subq_bad;

                if is_bad && self.active_speed_cap > 1.01 {
                    self.clean_streak_sectors = 0;
                    let next_cap = next_lower_speed(self.active_speed_cap);
                    self.active_speed_cap = next_cap;
                    self.state = DriveState::Seeking;
                    self.seek_countdown_sectors = 8; // Brief tracking stabilize pause
                    self.status_detail = Some(format!("DOWNSHIFT ({next_cap:.0}x)"));
                    self.push_log(format!(
                        "DOWNSHIFT: Read error at LBA {} — stepped speed cap down to {next_cap:.0}x.",
                        self.current_lba
                    ));
                    out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                    self.target_rpm = self.effective_target_rpm(self.current_lba, toc.total_sectors);
                    return;
                }

                if !is_bad && self.settings.auto_recover_speed && self.active_speed_cap < desired_cap {
                    self.clean_streak_sectors = self.clean_streak_sectors.saturating_add(1);
                    if self.clean_streak_sectors >= 300 {
                        self.clean_streak_sectors = 0;
                        let up = next_higher_speed(self.active_speed_cap, desired_cap);
                        self.active_speed_cap = up;
                        self.status_detail = None;
                        self.push_log(format!("SPEED RECOVER: Clean streak — stepped cap up to {up:.0}x."));
                    }
                }

                match self.settings.high_speed_audio {
                    HighSpeedAudioMode::Mute | HighSpeedAudioMode::EspBurst => {
                        out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                        self.current_lba = (self.current_lba + advance).min(toc.lead_out_lba);
                    }
                    HighSpeedAudioMode::Scrub => {
                        // Cue/Review Scrub: play 3 sectors at 1x pitch, then leap ahead.
                        if self.scrub_slice_rem == 0 {
                            self.scrub_slice_rem = 3;
                        }
                        sector_to_pcm_f32(&sector, &mut self.pcm_scratch, self.settings.volume * 0.65);
                        out_pcm.extend_from_slice(&self.pcm_scratch);
                        self.scrub_slice_rem -= 1;
                        if self.scrub_slice_rem == 0 {
                            let leap = (eff_spd * 3.0).round().max(1.0) as i32;
                            self.current_lba = (self.current_lba + leap).min(toc.lead_out_lba);
                        } else {
                            self.current_lba = (self.current_lba + 1).min(toc.lead_out_lba);
                        }
                    }
                    HighSpeedAudioMode::PitchShifted => {
                        sector_to_pcm_f32(&sector, &mut self.pcm_scratch, self.settings.volume);
                        for f in 0..588 {
                            let src_f = (((f as f32 * eff_spd) as usize) % 588).min(587);
                            out_pcm.push(self.pcm_scratch[src_f * 2]);
                            out_pcm.push(self.pcm_scratch[src_f * 2 + 1]);
                        }
                        self.current_lba = (self.current_lba + advance).min(toc.lead_out_lba);
                    }
                }
            }
            self.target_rpm = self.effective_target_rpm(self.current_lba, toc.total_sectors);
            return;
        }

        if is_data {
            // Data tracks never trigger Redbook audio concealment or scratch-skip recovery.
            self.consecutive_bad_sectors = 0;
            if self.settings.mute_data_tracks {
                out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
            } else {
                let mut sector = [0u8; RAW_SECTOR_BYTES];
                let _ = self.read_raw_sector(self.current_lba, &mut sector);
                sector_to_pcm_f32(&sector, &mut self.pcm_scratch, self.settings.volume);
                out_pcm.extend_from_slice(&self.pcm_scratch);
            }
        } else {
            let mut sector = [0u8; RAW_SECTOR_BYTES];
            let health_res = self.read_raw_sector_checked(self.current_lba, &mut sector);
            let subq_bad = self.has_raw_subchannel
                && self.last_sub_q.map(|q| !q.crc_valid).unwrap_or(false);
            let is_bad = matches!(health_res, Ok(SectorHealth::Unreadable) | Err(_)) || subq_bad;

            if !is_bad {
                self.consecutive_bad_sectors = 0;
                if self.status_detail.is_some() {
                    self.status_detail = None;
                }
                sector_to_pcm_f32(&sector, &mut self.pcm_scratch, self.settings.volume);
                if self.is_de_emphasis_active(&toc) {
                    self.deemph_filter.process_interleaved(&mut self.pcm_scratch);
                }
                self.last_clean_pcm.copy_from_slice(&self.pcm_scratch);
                if self.pcm_scratch.len() >= 2 {
                    self.last_clean_sample = (
                        self.pcm_scratch[self.pcm_scratch.len() - 2],
                        self.pcm_scratch[self.pcm_scratch.len() - 1],
                    );
                }
                out_pcm.extend_from_slice(&self.pcm_scratch);
            } else {
                self.consecutive_bad_sectors = self.consecutive_bad_sectors.saturating_add(1);
                self.total_bad_sectors = self.total_bad_sectors.saturating_add(1);
                let bad_n = self.consecutive_bad_sectors;

                if bad_n <= 2 {
                    // 1–2 bad sectors: conceal by smoothly fading from last clean sample toward 0.
                    self.status_detail = Some(format!("SECTOR ERROR (CONCEAL #{bad_n})"));
                    let (mut l, mut r) = self.last_clean_sample;
                    for frame in 0..588 {
                        let atten = 1.0 - (frame as f32 / 588.0);
                        out_pcm.push(l * atten);
                        out_pcm.push(r * atten);
                    }
                    l *= 0.15;
                    r *= 0.15;
                    self.last_clean_sample = (l, r);
                } else if bad_n <= 10 {
                    // 3–10 bad sectors: brief attenuated repeat on 3–4, then mute until cluster clears.
                    self.status_detail = Some(format!("SECTOR ERROR (CLUSTER #{bad_n})"));
                    if bad_n <= 4 {
                        let scale = if bad_n == 3 { 0.45 } else { 0.20 };
                        for &s in &self.last_clean_pcm {
                            out_pcm.push(s * scale);
                        }
                    } else {
                        out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                    }
                } else {
                    // 10+ bad sectors: enter SEEKING_RECOVERY and leap past the dead patch.
                    self.state = DriveState::SeekingRecovery;
                    self.status_detail = Some("SEEKING RECOVERY (SCRATCH SKIP)".into());
                    self.push_log(format!(
                        "SECTOR ERROR: {bad_n} consecutive bad sectors at LBA {} — entering SEEKING_RECOVERY.",
                        self.current_lba
                    ));
                    out_pcm.resize(out_pcm.len() + 588 * 2, 0.0);
                }
            }
        }

        self.target_rpm = self.effective_target_rpm(self.current_lba, toc.total_sectors);
        self.current_lba += 1;
    }

    /// Updates `settings.speed_multiplier` and resets the active speed cap.
    pub fn set_speed_multiplier(&mut self, speed: f32) {
        let clamped = speed.clamp(0.25, 52.0);
        self.settings.speed_multiplier = clamped;
        self.active_speed_cap = clamped;
        self.clean_streak_sectors = 0;
        if let Some(toc) = &self.active_toc {
            self.target_rpm = self.effective_target_rpm(self.current_lba, toc.total_sectors);
        }
    }

    fn compute_effective_speed(&self, toc: &DiscToc) -> f32 {
        if self.active_speed_cap <= 1.01 {
            return self.active_speed_cap;
        }
        let clv_1x = target_clv_rpm(self.current_lba, toc.total_sectors).max(200.0);
        (self.current_rpm / clv_1x).clamp(0.25, 52.0)
    }

    fn effective_target_rpm(&self, lba: i32, total_sectors: i32) -> f32 {
        if let Some(manual) = self.settings.manual_rpm_override {
            manual.max(0.0)
        } else if self.active_speed_cap > 1.01 {
            // CAV above 1x: constant angular velocity so inner tracks read slower and outer tracks reach cap.
            (200.0 * self.active_speed_cap).min(10_400.0)
        } else {
            target_clv_rpm(lba, total_sectors) * self.active_speed_cap.clamp(0.1, 1.0)
        }
    }

    fn step_spindle_rpm(&mut self) {
        if let Some(manual) = self.settings.manual_rpm_override {
            if !matches!(
                self.state,
                DriveState::Standby | DriveState::Stopped | DriveState::Error | DriveState::ForeignDiscReject
            ) {
                self.target_rpm = manual.max(0.0);
            }
        }
        if !self.settings.realistic_mechanics {
            self.current_rpm = self.target_rpm;
            return;
        }
        let dt = 1.0_f32 / 75.0_f32;
        let diff = self.target_rpm - self.current_rpm;
        if diff.abs() < 0.5 {
            self.current_rpm = self.target_rpm;
            return;
        }
        let scale = (self.target_rpm.max(self.current_rpm) / 500.0).max(1.0);
        let rate = if self.target_rpm == 0.0 {
            320.0 * scale // Coast down ~1.5s
        } else if diff > 0.0 {
            480.0 * scale // Spin-up ~1.0s
        } else {
            550.0 * scale // CLV outer-track slew
        };
        let step = rate * dt;
        if diff.abs() <= step {
            self.current_rpm = self.target_rpm;
        } else {
            self.current_rpm += diff.signum() * step;
        }
    }

    /// Returns a snapshot of current drive telemetry for UI & IPC.
    pub fn telemetry(&self) -> DriveTelemetry {
        let Some(toc) = &self.active_toc else {
            return DriveTelemetry {
                state: self.state,
                hotswapped: false,
                current_lba: 0,
                abs_msf: Msf::new(0, 2, 0),
                track: 0,
                index: 0,
                rel_msf: Msf::new(0, 0, 0),
                in_pregap: false,
                is_data_track: false,
                de_emphasis_active: false,
                sub_q: None,
                has_raw_subchannel: false,
                spin_rpm: self.current_rpm,
                consecutive_bad_sectors: self.consecutive_bad_sectors,
                total_bad_sectors: self.total_bad_sectors,
                status_detail: self.status_detail.clone(),
                effective_speed_x: 0.0,
                active_speed_cap: self.active_speed_cap,
                esp_fill_seconds: self.esp_buffer.len() as f32 / (44100.0 * 2.0),
                book_type: DiscBookType::RedBook,
                atip: None,
            };
        };

        let (track, index, rel_frames) = toc.locate_lba(self.current_lba);
        let is_data = toc
            .track_at_lba(self.current_lba)
            .map(|t| !t.mode.is_audio())
            .unwrap_or(false);

        DriveTelemetry {
            state: self.state,
            hotswapped: self.hotswapped,
            current_lba: self.current_lba,
            abs_msf: Msf::from_lba(self.current_lba),
            track,
            index,
            rel_msf: Msf::from_frames(rel_frames.abs()),
            in_pregap: rel_frames < 0,
            is_data_track: is_data,
            de_emphasis_active: self.is_de_emphasis_active(toc),
            sub_q: self.last_sub_q,
            has_raw_subchannel: self.has_raw_subchannel,
            spin_rpm: self.current_rpm,
            consecutive_bad_sectors: self.consecutive_bad_sectors,
            total_bad_sectors: self.total_bad_sectors,
            status_detail: self.status_detail.clone(),
            effective_speed_x: self.compute_effective_speed(toc),
            active_speed_cap: self.active_speed_cap,
            esp_fill_seconds: self.esp_buffer.len() as f32 / (44100.0 * 2.0),
            book_type: toc.classify_book(),
            atip: toc.atip.clone(),
        }
    }

    fn is_de_emphasis_active(&self, toc: &DiscToc) -> bool {
        match self.settings.de_emphasis {
            DeEmphasisMode::ForceOn => true,
            DeEmphasisMode::ForceOff => false,
            DeEmphasisMode::Auto => {
                let sub_pre = self.last_sub_q.map(|q| q.pre_emphasis()).unwrap_or(false);
                let toc_pre = toc
                    .track_at_lba(self.current_lba)
                    .map(|t| t.flags.pre_emphasis && t.mode.is_audio())
                    .unwrap_or(false);
                sub_pre || toc_pre
            }
        }
    }

    fn refresh_subchannel(&mut self) {
        let Some(toc) = &self.active_toc else { return };
        let Some(backing) = &self.backing else { return };

        let mut raw_sub = [0u8; SUBCHANNEL_BYTES];
        let has_raw = match self.cache.get_sub(self.current_lba, &mut raw_sub) {
            Some(found) => found,
            None => backing.read_subchannel(self.current_lba, &mut raw_sub).unwrap_or(false),
        };

        // Ignore all-zero 96-byte subchannel buffers so missing/zeroed .sub data never fails CRC-16.
        let sub_nonzero = has_raw && raw_sub.iter().any(|&b| b != 0);

        if sub_nonzero {
            self.has_raw_subchannel = true;
            let channels = deinterleave_pw(&raw_sub);
            self.last_sub_q = Some(decode_q_channel(&channels[1]));
            self.cdg.process_raw_subchannel(&raw_sub);
        } else {
            self.has_raw_subchannel = false;
            self.last_sub_q = Some(synthesize_q_channel(toc, self.current_lba));
        }
    }
}

const DOWNSHIFT_LADDER: &[f32] = &[52.0, 32.0, 16.0, 8.0, 4.0, 2.0, 1.0];

fn next_lower_speed(cur: f32) -> f32 {
    for &rung in DOWNSHIFT_LADDER {
        if rung < cur - 0.1 {
            return rung;
        }
    }
    1.0
}

fn next_higher_speed(cur: f32, max_cap: f32) -> f32 {
    for &rung in DOWNSHIFT_LADDER.iter().rev() {
        if rung > cur + 0.1 && rung <= max_cap + 0.1 {
            return rung;
        }
    }
    max_cap
}

/// Computes target 1x CLV spindle speed (~500 RPM inner track to ~200 RPM outer track).
fn target_clv_rpm(lba: i32, total_sectors: i32) -> f32 {
    let progress = (lba as f32 / total_sectors.max(1) as f32).clamp(0.0, 1.0);
    500.0 - progress * 300.0
}

/// Detects oversized (>99:59:59 / 450,000 sectors) or UDF/DVD images (BEA01, NSR02, NSR03).
fn detect_foreign_or_dvd(image: &dyn DiscImage, toc: &DiscToc) -> Option<String> {
    if toc.total_sectors > MAX_CD_SECTORS || toc.lead_out_lba > MAX_CD_SECTORS {
        return Some(format!(
            "ERR: Foreign/DVD Disc ({} sectors > {MAX_CD_SECTORS} CD limit)",
            toc.total_sectors
        ));
    }
    let first_is_data = toc.tracks.first().map(|t| !t.mode.is_audio()).unwrap_or(false);
    if !first_is_data {
        return None;
    }

    let mut sec = [0u8; RAW_SECTOR_BYTES];
    for lba in 16..=22 {
        if lba >= toc.total_sectors {
            break;
        }
        if image.read_sector(lba, &mut sec).is_ok() {
            // Check both 2048-byte user offset (1..6) and 2352-byte Mode1/Mode2 sync+header offset (17..22 / 25..30).
            for off in [1usize, 17, 25] {
                if let Some(id) = sec.get(off..off + 5) {
                    if id == b"BEA01" || id == b"NSR02" || id == b"NSR03" {
                        return Some("ERR: DVD / UDF Volume Descriptor Detected".into());
                    }
                }
            }
        }
    }
    None
}
