//! Main 780Emu eframe application implementing the Redumper-GUI-style layout,
//! hotswap controls, Redbook toggles, TOC/Subchannel inspector, and CD+G overlay.

use crate::disc_widget::paint_spinning_disc;
use crate::theme::{apply_theme, AppTheme, Palette};
use eframe::egui;
use parking_lot::Mutex;
use cd780emu_audio::AudioEngine;
use cd780emu_core::{
    BufferMode, BurnProgress, DeEmphasisMode, DiscBookType, DriveSimulator, DriveState,
    HighSpeedAudioMode, Msf, OrangeBookMediaType, OrangeBookState, OrangeWriteMode, StagedItem,
    CAPACITY_74MIN_SECTORS, CAPACITY_80MIN_SECTORS, CDG_HEIGHT, CDG_WIDTH,
};
use cd780emu_ipc::{IpcServer, DEFAULT_IPC_ADDR};
use cd780emu_readers::iso_reader::{browse_iso_root, IsoFileEntry};
use cd780emu_readers::orange_book::{
    burn_staged_items, create_blank_orange_disc, erase_orange_cdrw, finalize_orange_disc,
};
use cd780emu_readers::{
    enumerate_physical_drives, open_disc_image, open_physical_drive, BackendCapabilities,
};
use cd780emu_vdrive::VirtualDriveManager;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Default)]
struct StagedTreeNode {
    subdirs: BTreeMap<String, StagedTreeNode>,
    files: Vec<(String, u64)>,
    total_files: usize,
    total_bytes: u64,
}

impl StagedTreeNode {
    fn from_items(items: &[StagedItem]) -> Self {
        let mut root = Self::default();
        for item in items {
            match item {
                StagedItem::DataFile {
                    disc_name,
                    size_bytes,
                    ..
                } => {
                    let parts: Vec<&str> = disc_name
                        .split(['/', '\\'])
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !parts.is_empty() {
                        root.insert_file(&parts, *size_bytes);
                    }
                }
                StagedItem::EmptyDir { disc_path } => {
                    let parts: Vec<&str> = disc_path
                        .split(['/', '\\'])
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !parts.is_empty() {
                        root.ensure_dir(&parts);
                    }
                }
                StagedItem::AudioTrack { .. } => {}
            }
        }
        root
    }

    fn insert_file(&mut self, parts: &[&str], size: u64) {
        self.total_files += 1;
        self.total_bytes += size;
        if parts.len() == 1 {
            self.files.push((parts[0].to_string(), size));
        } else {
            self.subdirs
                .entry(parts[0].to_string())
                .or_default()
                .insert_file(&parts[1..], size);
        }
    }

    fn ensure_dir(&mut self, parts: &[&str]) {
        if let Some((first, rest)) = parts.split_first() {
            let child = self.subdirs.entry((*first).to_string()).or_default();
            if !rest.is_empty() {
                child.ensure_dir(rest);
            }
        }
    }
}

fn render_staged_tree(ui: &mut egui::Ui, node: &StagedTreeNode, id_prefix: &str) {
    for (dir_name, child) in &node.subdirs {
        let label = format!(
            "[DIR] {dir_name} ({} files, {:.1} MB)",
            child.total_files,
            child.total_bytes as f64 / (1024.0 * 1024.0)
        );
        egui::CollapsingHeader::new(egui::RichText::new(label).monospace().size(11.0))
            .id_salt(format!("{id_prefix}/{dir_name}"))
            .default_open(false)
            .show(ui, |ui| {
                render_staged_tree(ui, child, &format!("{id_prefix}/{dir_name}"));
            });
    }
    for (fname, size) in &node.files {
        ui.monospace(
            egui::RichText::new(format!("  {fname} ({} KB)", size.div_ceil(1024))).size(10.5),
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionsTab {
    Drive,
    Speed,
    Orange,
    BufferIpc,
    DiagTest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TocTab {
    TocSub,
    IsoFiles,
}

pub struct Cd780EmuApp {
    drive: Arc<Mutex<DriveSimulator>>,
    _audio: Option<AudioEngine>,
    ipc_pcm_tap: Arc<Mutex<VecDeque<f32>>>,
    ipc_server: Option<IpcServer>,
    ipc_enabled: bool,
    vdrive: Arc<Mutex<VirtualDriveManager>>,

    theme: AppTheme,
    show_options: bool,
    options_tab: OptionsTab,
    show_toc_sub: bool,
    toc_tab: TocTab,
    show_cdg: bool,
    log_expanded: bool,
    show_about: bool,

    selected_path: String,
    physical_drives: Vec<String>,
    selected_physical_idx: Option<usize>,
    capabilities: BackendCapabilities,
    iso_entries: Vec<IsoFileEntry>,

    staged_items: Vec<StagedItem>,
    staged_tree: StagedTreeNode,
    orange_write_mode: OrangeWriteMode,
    burn_progress: Arc<Mutex<BurnProgress>>,
    burn_reload_pending: Arc<Mutex<Option<PathBuf>>>,

    disc_angle: f32,
    last_frame_time: f64,
    last_diag_time: f64,
    last_underruns: usize,
    cdg_rgba: Vec<u8>,
    cdg_texture: Option<egui::TextureHandle>,
}

impl Cd780EmuApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let drive = Arc::new(Mutex::new(DriveSimulator::new()));
        let ipc_pcm_tap = Arc::new(Mutex::new(VecDeque::with_capacity(44100 * 2)));

        let audio = match AudioEngine::start(drive.clone(), Some(ipc_pcm_tap.clone())) {
            Ok(a) => {
                drive
                    .lock()
                    .push_log(format!("Audio output initialized: {} ({} Hz)", a.device_name, a.sample_rate));
                Some(a)
            }
            Err(e) => {
                drive.lock().push_log(format!("Audio init warning: {e}"));
                None
            }
        };

        let ipc_server = match IpcServer::start(DEFAULT_IPC_ADDR, drive.clone(), ipc_pcm_tap.clone()) {
            Ok(srv) => {
                drive
                    .lock()
                    .push_log(format!("IPC server listening on {}", srv.addr));
                Some(srv)
            }
            Err(e) => {
                drive.lock().push_log(format!("IPC server warning: {e}"));
                None
            }
        };

        let physical_drives = enumerate_physical_drives();
        let capabilities = BackendCapabilities::detect();
        apply_theme(&cc.egui_ctx, AppTheme::Dark);

        Self {
            drive,
            _audio: audio,
            ipc_pcm_tap,
            ipc_enabled: ipc_server.is_some(),
            ipc_server,
            vdrive: Arc::new(Mutex::new(VirtualDriveManager::new())),
            theme: AppTheme::Dark,
            show_options: false,
            options_tab: OptionsTab::Drive,
            show_toc_sub: false,
            toc_tab: TocTab::TocSub,
            show_cdg: false,
            log_expanded: false,
            show_about: false,
            selected_path: String::new(),
            physical_drives,
            selected_physical_idx: None,
            capabilities,
            iso_entries: Vec::new(),
            staged_items: Vec::new(),
            staged_tree: StagedTreeNode::default(),
            orange_write_mode: OrangeWriteMode::SimulatedBurnSpeed,
            burn_progress: Arc::new(Mutex::new(BurnProgress::default())),
            burn_reload_pending: Arc::new(Mutex::new(None)),
            disc_angle: 0.0,
            last_frame_time: 0.0,
            last_diag_time: 0.0,
            last_underruns: 0,
            cdg_rgba: vec![0u8; CDG_WIDTH * CDG_HEIGHT * 4],
            cdg_texture: None,
        }
    }

    fn browse_and_load(&mut self, force_hotswap: bool) {
        let picked = rfd::FileDialog::new()
            .add_filter(
                "CD Images",
                &[
                    "cue", "ccd", "toc", "fulltoc", "scram", "subcode", "state", "chd", "iso",
                    "reborange", "aaruf", "aif", "mds", "mdf", "mdx", "b5t", "b6t", "nrg", "cdi",
                    "cif", "c2d",
                ],
            )
            .pick_file();

        if let Some(path) = picked {
            self.load_path(path, force_hotswap);
        }
    }

    fn load_path(&mut self, path: PathBuf, force_hotswap: bool) {
        self.selected_path = path.display().to_string();
        match open_disc_image(&path) {
            Ok(img) => {
                let mut d = self.drive.lock();
                let prev = d.settings.hotswap_preserve_toc;
                if force_hotswap {
                    d.settings.hotswap_preserve_toc = true;
                }
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("disc");
                d.load_disc(img, name);
                if force_hotswap {
                    d.settings.hotswap_preserve_toc = prev;
                }
                drop(d);
                self.iso_entries = browse_iso_root(&mut self.drive.lock());
            }
            Err(e) => {
                self.drive.lock().push_log(format!("LOAD ERROR: {e}"));
            }
        }
    }

    fn stage_host_paths(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            self.stage_path_with_prefix(&p, "");
        }
        self.staged_tree = StagedTreeNode::from_items(&self.staged_items);
    }

    fn stage_path_with_prefix(&mut self, p: &PathBuf, prefix: &str) {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ITEM")
            .to_string();
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };

        if p.is_dir() {
            if let Ok(rd) = std::fs::read_dir(p) {
                let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
                children.sort();
                if children.is_empty() {
                    self.staged_items.push(StagedItem::EmptyDir { disc_path: rel });
                } else {
                    for child in children {
                        self.stage_path_with_prefix(&child, &rel);
                    }
                }
            }
            return;
        }
        if !p.is_file() {
            return;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        if ext == "wav" && prefix.is_empty() {
            let sectors = (size.saturating_sub(44) / 2352).max(1) as i32;
            self.staged_items.push(StagedItem::AudioTrack {
                host_path: p.clone(),
                title: name,
                sectors,
            });
        } else {
            self.staged_items.push(StagedItem::DataFile {
                host_path: p.clone(),
                disc_name: rel,
                size_bytes: size,
            });
        }
    }
}

impl eframe::App for Cd780EmuApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = ctx.input(|i| i.time);
        let dt = if self.last_frame_time > 0.0 {
            (now - self.last_frame_time) as f32
        } else {
            1.0 / 60.0
        };
        self.last_frame_time = now;

        // Reload Orange Book disc if a background burn thread just completed.
        let reload_opt = self.burn_reload_pending.lock().take();
        if let Some(reload_path) = reload_opt {
            self.load_path(reload_path, false);
        }

        // Handle drag-and-drop files onto the window (stage onto Orange Book disc, or load image).
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            if self.drive.lock().telemetry().book_type == DiscBookType::OrangeBook {
                self.stage_host_paths(dropped);
                self.options_tab = OptionsTab::Orange;
                self.show_options = true;
            } else if let Some(first) = dropped.into_iter().next() {
                self.load_path(first, false);
            }
        }

        // Slow 1 Hz timer to report audio callback underruns without touching the audio thread.
        if now - self.last_diag_time >= 1.0 {
            self.last_diag_time = now;
            if let Some(audio) = &self._audio {
                let cur = audio.diagnostics.underrun_count();
                if cur > self.last_underruns {
                    let delta = cur - self.last_underruns;
                    self.last_underruns = cur;
                    self.drive.lock().push_log(format!(
                        "AUDIO UNDERRUN: +{delta} frames (total: {cur}, max splice jump: {:.4})",
                        audio.diagnostics.max_splice_jump()
                    ));
                }
            }
        }

        let pal = Palette::for_theme(self.theme);
        let telemetry = self.drive.lock().telemetry();

        if telemetry.spin_rpm > 0.0 {
            // Visual angular speed scaled smoothly for 60fps legibility (1x..52x).
            let visual_rps = (telemetry.spin_rpm / 60.0).clamp(0.0, 18.0);
            self.disc_angle = (self.disc_angle + visual_rps * std::f32::consts::TAU * dt)
                % std::f32::consts::TAU;
            ctx.request_repaint();
        }

        // Top Control Bar (Redumper-GUI layout)
        egui::TopBottomPanel::top("top_bar")
            .frame(egui::Frame::none().fill(pal.panel).inner_margin(8.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("DRIVE ▸").color(pal.muted_text).monospace());
                    let drive_label = self
                        .selected_physical_idx
                        .and_then(|i| self.physical_drives.get(i))
                        .map(|s| s.as_str())
                        .unwrap_or("(image)");
                    egui::ComboBox::from_id_salt("drive_combo")
                        .selected_text(drive_label)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(self.selected_physical_idx.is_none(), "(image)")
                                .clicked()
                            {
                                self.selected_physical_idx = None;
                            }
                            for (i, dev) in self.physical_drives.clone().iter().enumerate() {
                                if ui
                                    .selectable_label(self.selected_physical_idx == Some(i), dev)
                                    .clicked()
                                {
                                    self.selected_physical_idx = Some(i);
                                    match open_physical_drive(dev) {
                                        Ok(img) => self.drive.lock().load_disc(img, dev),
                                        Err(e) => self
                                            .drive
                                            .lock()
                                            .push_log(format!("PHYSICAL DRIVE ERROR: {e}")),
                                    }
                                }
                            }
                        });
                    if ui.button("↻").on_hover_text("Refresh optical drives (libcdio)").clicked() {
                        self.physical_drives = enumerate_physical_drives();
                    }
                });

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("PATH ▸").color(pal.muted_text).monospace());
                    if ui.button("BROWSE").clicked() {
                        self.browse_and_load(false);
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.selected_path)
                            .desired_width(ui.available_width() - 10.0)
                            .hint_text("Select .cue / .ccd / .toc / .chd / .aaruf / .mds / .nrg ..."),
                    );
                });

                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    let play_btn = egui::Button::new(
                        egui::RichText::new("▶ PLAY").color(pal.green_text).strong(),
                    )
                    .fill(pal.green_fill);
                    if ui.add(play_btn).clicked() {
                        self.drive.lock().play();
                    }

                    if ui.button("⏸ PAUSE").clicked() {
                        self.drive.lock().pause();
                    }

                    let stop_btn = egui::Button::new(
                        egui::RichText::new("■ STOP").color(pal.red_text).strong(),
                    )
                    .fill(pal.red_fill);
                    if ui.add(stop_btn).clicked() {
                        self.drive.lock().stop();
                    }

                    if ui.button("⏏ EJECT").clicked() {
                        let _ = self.vdrive.lock().unmount();
                        self.drive.lock().eject();
                    }

                    let hotswap_btn = egui::Button::new(
                        egui::RichText::new("⇄ HOTSWAP").color(pal.amber_text).strong(),
                    )
                    .fill(pal.amber_fill);
                    if ui
                        .add(hotswap_btn)
                        .on_hover_text("Swap underlying disc image without unloading previous TOC")
                        .clicked()
                    {
                        self.browse_and_load(true);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let opt_label = if self.show_options { "▲ OPTIONS" } else { "▼ OPTIONS" };
                        if ui.selectable_label(self.show_options, opt_label).clicked() {
                            self.show_options = !self.show_options;
                        }
                        if ui
                            .selectable_label(self.show_toc_sub, "VIEW TOC/SUB")
                            .clicked()
                        {
                            self.show_toc_sub = !self.show_toc_sub;
                        }
                    });
                });
            });

        // Bottom Footer (THEME & ABOUT) + Collapsible LOG Drawer
        egui::TopBottomPanel::bottom("footer")
            .frame(egui::Frame::none().fill(pal.panel).inner_margin(6.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("THEME ▸").color(pal.muted_text).monospace());
                    egui::ComboBox::from_id_salt("theme_combo")
                        .selected_text(match self.theme {
                            AppTheme::Dark => "Dark",
                            AppTheme::Light => "Light",
                        })
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(&mut self.theme, AppTheme::Dark, "Dark")
                                .clicked()
                            {
                                apply_theme(ctx, AppTheme::Dark);
                            }
                            if ui
                                .selectable_value(&mut self.theme, AppTheme::Light, "Light")
                                .clicked()
                            {
                                apply_theme(ctx, AppTheme::Light);
                            }
                        });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("ABOUT").clicked() {
                            self.show_about = !self.show_about;
                        }
                    });
                });
            });

        egui::TopBottomPanel::bottom("log_panel")
            .resizable(false)
            .frame(egui::Frame::none().fill(pal.bg).inner_margin(6.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("LOG").color(pal.muted_text).monospace());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("CLEAR").clicked() {
                            self.drive.lock().logs.clear();
                        }
                        let exp = if self.log_expanded { "COLLAPSE" } else { "EXPAND" };
                        if ui.button(exp).clicked() {
                            self.log_expanded = !self.log_expanded;
                        }
                    });
                });

                let log_height = if self.log_expanded { 140.0 } else { 44.0 };
                egui::ScrollArea::vertical()
                    .max_height(log_height)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        let d = self.drive.lock();
                        for line in &d.logs {
                            ui.label(
                                egui::RichText::new(line)
                                    .monospace()
                                    .size(11.5)
                                    .color(pal.muted_text),
                            );
                        }
                    });
            });

        // Collapsible Tabbed Options Drawer (Right Side)
        if self.show_options {
            egui::SidePanel::right("options_panel")
                .default_width(295.0)
                .frame(egui::Frame::none().fill(pal.panel).inner_margin(10.0))
                .show(ctx, |ui| {
                    ui.heading("OPTIONS");
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.options_tab, OptionsTab::Drive, "Drive");
                        ui.selectable_value(&mut self.options_tab, OptionsTab::Speed, "Speed");
                        ui.selectable_value(&mut self.options_tab, OptionsTab::Orange, "Orange");
                        ui.selectable_value(&mut self.options_tab, OptionsTab::BufferIpc, "RAM/IPC");
                        ui.selectable_value(&mut self.options_tab, OptionsTab::DiagTest, "Diag");
                    });
                    ui.separator();

                    egui::ScrollArea::vertical().show(ui, |ui| match self.options_tab {
                        OptionsTab::Drive => {
                            let mut d = self.drive.lock();
                            ui.checkbox(
                                &mut d.settings.hotswap_preserve_toc,
                                "Hotswap Mode (Preserve TOC)",
                            );
                            ui.checkbox(
                                &mut d.settings.mute_data_tracks,
                                "Mute Data Tracks (Mode 1/2)",
                            );
                            ui.checkbox(
                                &mut d.settings.play_pregaps,
                                "Play Pregaps / HTOA (Index 00)",
                            );
                            ui.checkbox(
                                &mut d.settings.realistic_mechanics,
                                "Realistic 1x Spin-up & Seek",
                            );
                            ui.checkbox(
                                &mut d.settings.legacy_cdda_only,
                                "Legacy CD-DA Player Mode (reject blank/open)",
                            );
                            drop(d);

                            ui.checkbox(&mut self.show_cdg, "CD+G Graphics Overlay");

                            ui.add_space(8.0);
                            ui.label("De-emphasis (50/15 µs):");
                            {
                                let mut d = self.drive.lock();
                                ui.horizontal(|ui| {
                                    ui.selectable_value(&mut d.settings.de_emphasis, DeEmphasisMode::Auto, "Auto");
                                    ui.selectable_value(&mut d.settings.de_emphasis, DeEmphasisMode::ForceOn, "On");
                                    ui.selectable_value(&mut d.settings.de_emphasis, DeEmphasisMode::ForceOff, "Off");
                                });
                                ui.add_space(8.0);
                                ui.add(egui::Slider::new(&mut d.settings.volume, 0.0..=1.0).text("Volume"));
                            }
                        }
                        OptionsTab::Speed => {
                            let mut d = self.drive.lock();
                            let mut desired_spd = d.settings.speed_multiplier;
                            ui.label("Speed Cap (CAV above 1x):");
                            ui.horizontal(|ui| {
                                for preset in [1.0_f32, 4.0, 16.0, 52.0] {
                                    if ui
                                        .selectable_label(
                                            (desired_spd - preset).abs() < 0.05,
                                            format!("{preset:.0}x"),
                                        )
                                        .clicked()
                                    {
                                        desired_spd = preset;
                                    }
                                }
                            });
                            ui.add(
                                egui::Slider::new(&mut desired_spd, 0.25..=52.0)
                                    .logarithmic(true)
                                    .text("Max Cap (x)"),
                            );
                            if (desired_spd - d.settings.speed_multiplier).abs() > 0.001 {
                                d.set_speed_multiplier(desired_spd);
                            }
                            ui.checkbox(
                                &mut d.settings.auto_recover_speed,
                                "Auto-recover speed after clean streak",
                            );

                            ui.add_space(8.0);
                            ui.label("High-Speed Audio (>1x):");
                            ui.horizontal(|ui| {
                                ui.selectable_value(&mut d.settings.high_speed_audio, HighSpeedAudioMode::Mute, "Mute");
                                ui.selectable_value(&mut d.settings.high_speed_audio, HighSpeedAudioMode::Scrub, "Scrub");
                                ui.selectable_value(&mut d.settings.high_speed_audio, HighSpeedAudioMode::EspBurst, "ESP");
                                ui.selectable_value(&mut d.settings.high_speed_audio, HighSpeedAudioMode::PitchShifted, "Pitch");
                            });
                            if d.settings.high_speed_audio == HighSpeedAudioMode::EspBurst {
                                ui.label(
                                    egui::RichText::new(format!("ESP Buffer: {:.1}s / 8.0s", telemetry.esp_fill_seconds))
                                        .size(11.0)
                                        .color(pal.accent),
                                );
                            }

                            ui.add_space(8.0);
                            let mut is_manual_rpm = d.settings.manual_rpm_override.is_some();
                            if ui.checkbox(&mut is_manual_rpm, "Manual RPM Override").changed() {
                                d.settings.manual_rpm_override = if is_manual_rpm {
                                    Some(telemetry.spin_rpm.max(500.0))
                                } else {
                                    None
                                };
                            }
                            if let Some(rpm) = d.settings.manual_rpm_override.as_mut() {
                                ui.add(egui::Slider::new(rpm, 0.0..=12000.0).text("Target RPM"));
                            } else {
                                let mode_lbl = if telemetry.active_speed_cap > 1.01 {
                                    format!(
                                        "Spindle: CAV ({:.1}x eff / {:.0}x cap)",
                                        telemetry.effective_speed_x, telemetry.active_speed_cap
                                    )
                                } else {
                                    "Spindle: 1x CLV scaling".to_string()
                                };
                                ui.label(egui::RichText::new(mode_lbl).size(11.0).color(pal.muted_text));
                            }
                            ui.add_space(4.0);
                            if ui.small_button("Reset 1x Auto CLV").clicked() {
                                d.set_speed_multiplier(1.0);
                                d.settings.manual_rpm_override = None;
                            }
                        }
                        OptionsTab::Orange => {
                            ui.label(egui::RichText::new("CREATE BLANK ORANGE BOOK").strong().size(11.5));
                            ui.horizontal(|ui| {
                                if ui.small_button("CD-R 74m").clicked() {
                                    if let Some(mut p) = rfd::FileDialog::new()
                                        .set_file_name("blank_cdr_74m.reborange")
                                        .save_file()
                                    {
                                        if p.extension().is_none() {
                                            p.set_extension("reborange");
                                        }
                                        if let Err(e) = create_blank_orange_disc(
                                            &p,
                                            OrangeBookMediaType::CdR,
                                            CAPACITY_74MIN_SECTORS,
                                            52,
                                        ) {
                                            self.drive.lock().push_log(format!("ORANGE ERROR: {e}"));
                                        } else {
                                            self.load_path(p, false);
                                        }
                                    }
                                }
                                if ui.small_button("CD-R 80m").clicked() {
                                    if let Some(mut p) = rfd::FileDialog::new()
                                        .set_file_name("blank_cdr_80m.reborange")
                                        .save_file()
                                    {
                                        if p.extension().is_none() {
                                            p.set_extension("reborange");
                                        }
                                        if let Err(e) = create_blank_orange_disc(
                                            &p,
                                            OrangeBookMediaType::CdR,
                                            CAPACITY_80MIN_SECTORS,
                                            52,
                                        ) {
                                            self.drive.lock().push_log(format!("ORANGE ERROR: {e}"));
                                        } else {
                                            self.load_path(p, false);
                                        }
                                    }
                                }
                                if ui.small_button("CD-RW 80m").clicked() {
                                    if let Some(mut p) = rfd::FileDialog::new()
                                        .set_file_name("blank_cdrw_80m.reborange")
                                        .save_file()
                                    {
                                        if p.extension().is_none() {
                                            p.set_extension("reborange");
                                        }
                                        if let Err(e) = create_blank_orange_disc(
                                            &p,
                                            OrangeBookMediaType::CdRw,
                                            CAPACITY_80MIN_SECTORS,
                                            24,
                                        ) {
                                            self.drive.lock().push_log(format!("ORANGE ERROR: {e}"));
                                        } else {
                                            self.load_path(p, false);
                                        }
                                    }
                                }
                            });

                            ui.separator();
                            if let Some(atip) = &telemetry.atip {
                                ui.monospace(format!(
                                    "ATIP: {} | {} | Max {}x",
                                    atip.media_type.label(),
                                    atip.state.label(),
                                    atip.rated_max_speed_x
                                ));
                                ui.monospace(format!(
                                    "Free: {} sec ({:.1} MB) | Sess: {}",
                                    atip.free_sectors(),
                                    atip.free_mb(),
                                    atip.sessions_count
                                ));
                            } else {
                                ui.label(
                                    egui::RichText::new("Load or create a .reborange disc to burn.")
                                        .size(11.0)
                                        .color(pal.muted_text),
                                );
                            }

                            ui.add_space(6.0);
                            ui.label("Write Mode:");
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    &mut self.orange_write_mode,
                                    OrangeWriteMode::SimulatedBurnSpeed,
                                    "Simulated Burn",
                                );
                                ui.selectable_value(
                                    &mut self.orange_write_mode,
                                    OrangeWriteMode::UnthrottledStorage,
                                    "Unthrottled",
                                );
                            });

                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if ui.small_button("Stage Files...").clicked() {
                                    if let Some(files) = rfd::FileDialog::new().pick_files() {
                                        self.stage_host_paths(files);
                                    }
                                }
                                if ui.small_button("Stage Folder...").clicked() {
                                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                        self.stage_host_paths(vec![folder]);
                                    }
                                }
                                if ui.small_button("Clear Staged").clicked() {
                                    self.staged_items.clear();
                                    self.staged_tree = StagedTreeNode::default();
                                }
                            });
                            ui.label(
                                egui::RichText::new(format!(
                                    "Staged: {} item(s) ({:.1} MB) — drag & drop files/folders",
                                    self.staged_items.len(),
                                    self.staged_tree.total_bytes as f64 / (1024.0 * 1024.0)
                                ))
                                .size(11.0)
                                .color(pal.muted_text),
                            );
                            render_staged_tree(ui, &self.staged_tree, "staged_root");
                            for item in &self.staged_items {
                                if let StagedItem::AudioTrack { title, sectors, .. } = item {
                                    ui.monospace(
                                        egui::RichText::new(format!("[AUDIO] {title} ({sectors} sec)"))
                                            .size(10.5),
                                    );
                                }
                            }

                            let burn_prog = self.burn_progress.lock().clone();
                            if burn_prog.active {
                                let frac = if burn_prog.total_sectors > 0 {
                                    burn_prog.written_sectors as f32 / burn_prog.total_sectors as f32
                                } else {
                                    0.0
                                };
                                ui.add(egui::ProgressBar::new(frac).text(&burn_prog.phase));
                                ctx.request_repaint();
                            } else if let Some(atip) = &telemetry.atip {
                                let img_path = PathBuf::from(&self.selected_path);
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    let can_burn = atip.state != OrangeBookState::Finalized && !self.staged_items.is_empty();
                                    if ui.add_enabled(can_burn, egui::Button::new("Burn (Open)")).clicked() {
                                        let items = self.staged_items.drain(..).collect::<Vec<_>>();
                                        self.staged_tree = StagedTreeNode::default();
                                        let mode = self.orange_write_mode;
                                        let spd = telemetry.active_speed_cap.max(1.0);
                                        let prog = self.burn_progress.clone();
                                        let reload = self.burn_reload_pending.clone();
                                        let drv = self.drive.clone();
                                        let p_clone = img_path.clone();
                                        self.drive.lock().push_log(format!(
                                            "BURN: Writing {} item(s) (open session) @ {spd:.0}x...",
                                            items.len()
                                        ));
                                        std::thread::spawn(move || {
                                            if let Err(e) = burn_staged_items(&p_clone, &items, mode, spd, false, prog.clone()) {
                                                prog.lock().active = false;
                                                drv.lock().push_log(format!("BURN ERROR: {e}"));
                                            } else {
                                                drv.lock().push_log("BURN COMPLETE: Session written (open).");
                                                *reload.lock() = Some(p_clone);
                                            }
                                        });
                                    }
                                    if ui.add_enabled(can_burn, egui::Button::new("Burn & Finalize")).clicked() {
                                        let items = self.staged_items.drain(..).collect::<Vec<_>>();
                                        self.staged_tree = StagedTreeNode::default();
                                        let mode = self.orange_write_mode;
                                        let spd = telemetry.active_speed_cap.max(1.0);
                                        let prog = self.burn_progress.clone();
                                        let reload = self.burn_reload_pending.clone();
                                        let drv = self.drive.clone();
                                        let p_clone = img_path.clone();
                                        self.drive.lock().push_log(format!(
                                            "BURN: Writing {} item(s) (finalize) @ {spd:.0}x...",
                                            items.len()
                                        ));
                                        std::thread::spawn(move || {
                                            if let Err(e) = burn_staged_items(&p_clone, &items, mode, spd, true, prog.clone()) {
                                                prog.lock().active = false;
                                                drv.lock().push_log(format!("BURN ERROR: {e}"));
                                            } else {
                                                drv.lock().push_log("BURN COMPLETE: Disc finalized.");
                                                *reload.lock() = Some(p_clone);
                                            }
                                        });
                                    }
                                });
                                ui.horizontal(|ui| {
                                    if atip.state == OrangeBookState::OpenSession && ui.small_button("Finalize Now").clicked() {
                                        let _ = finalize_orange_disc(&img_path);
                                        self.load_path(img_path.clone(), false);
                                    }
                                    if atip.media_type == OrangeBookMediaType::CdRw && ui.small_button("Erase CD-RW").clicked() {
                                        let _ = erase_orange_cdrw(&img_path);
                                        self.load_path(img_path.clone(), false);
                                    }
                                });
                            }
                        }
                        OptionsTab::BufferIpc => {
                            let mut d = self.drive.lock();
                            ui.label("RAM / Buffer Mode:");
                            let mut mode = d.settings.buffer_mode;
                            ui.horizontal(|ui| {
                                ui.selectable_value(&mut mode, BufferMode::Direct, "Direct");
                                ui.selectable_value(&mut mode, BufferMode::ChunkedLookahead, "Chunks (256)");
                                ui.selectable_value(&mut mode, BufferMode::FullRam, "Full RAM");
                            });
                            if mode != d.settings.buffer_mode {
                                d.set_buffer_mode(mode);
                            }
                            let cache_mb = d.cache_bytes_used() as f64 / (1024.0 * 1024.0);
                            ui.label(
                                egui::RichText::new(format!("RAM Cache: {cache_mb:.2} MB"))
                                    .size(11.0)
                                    .color(pal.muted_text),
                            );
                            drop(d);

                            ui.separator();
                            if ui.checkbox(&mut self.ipc_enabled, "IPC Server (127.0.0.1:19750)").changed() {
                                if self.ipc_enabled && self.ipc_server.is_none() {
                                    self.ipc_server =
                                        IpcServer::start(DEFAULT_IPC_ADDR, self.drive.clone(), self.ipc_pcm_tap.clone()).ok();
                                } else if !self.ipc_enabled {
                                    self.ipc_server = None;
                                }
                            }

                            ui.separator();
                            ui.label(egui::RichText::new("VIRTUAL OS DRIVE").strong().size(11.5));
                            let vstatus = self.vdrive.lock().status();
                            ui.label(format!("Backend: {}", vstatus.backend_name));
                            if let Some(mp) = &vstatus.mount_point {
                                ui.monospace(format!("Mounted: {mp}"));
                            }
                            ui.horizontal(|ui| {
                                if !vstatus.mounted {
                                    if ui.button("Mount to OS").clicked() {
                                        let src = if self.selected_path.is_empty() {
                                            None
                                        } else {
                                            Some(PathBuf::from(&self.selected_path))
                                        };
                                        let clone_opt = self.drive.lock().backing_clone();
                                        match clone_opt {
                                            Some((toc, img)) => {
                                                let vd = self.vdrive.clone();
                                                let drv = self.drive.clone();
                                                drv.lock().push_log("VDRIVE: Exporting & mounting disc in background...");
                                                std::thread::spawn(move || {
                                                    let res = vd.lock().mount(&toc, img.as_ref(), src.as_deref());
                                                    match res {
                                                        Ok(mp) => drv.lock().push_log(format!("VDRIVE: Mounted at {mp}")),
                                                        Err(e) => drv.lock().push_log(format!("VDRIVE ERROR: {e}")),
                                                    }
                                                });
                                            }
                                            None => {
                                                self.drive.lock().push_log("VDRIVE ERROR: No disc loaded to mount");
                                            }
                                        }
                                    }
                                } else {
                                    if ui.button("Unmount OS Drive").clicked() {
                                        let _ = self.vdrive.lock().unmount();
                                        self.drive.lock().push_log("VDRIVE: Unmounted virtual drive.");
                                    }
                                    if let Some(mp) = &vstatus.mount_point {
                                        if ui.small_button("Open").clicked() {
                                            #[cfg(target_os = "macos")]
                                            let _ = std::process::Command::new("open").arg(mp).spawn();
                                        }
                                    }
                                }
                            });
                            ui.label(
                                egui::RichText::new(vstatus.note)
                                    .size(10.5)
                                    .color(pal.muted_text),
                            );

                            ui.separator();
                            ui.label(egui::RichText::new("READER BACKENDS").strong().size(11.5));
                            ui.label("• Pure-Rust: CUE/BIN/SUB, CCD/IMG/SUB, CHD, MDS/MDF/MDX, B5T/B6T, TOC/BIN, NRG, CDI, CIF, C2D, AaruFormat");
                            ui.label(format!(
                                "• GNU libcdio (Physical CDs): {}",
                                if self.capabilities.libcdio_available { "Detected" } else { "Not found (optional)" }
                            ));
                        }
                        OptionsTab::DiagTest => {
                            ui.label(egui::RichText::new("AUDIO DIAGNOSTICS").strong().size(11.5));
                            if let Some(audio) = &self._audio {
                                let underruns = audio.diagnostics.underrun_count();
                                let max_jump = audio.diagnostics.max_splice_jump();
                                ui.monospace(format!("Device: {} Hz", audio.sample_rate));
                                ui.monospace(format!("Underruns: {underruns}"));
                                ui.horizontal(|ui| {
                                    ui.monospace(format!("Max Splice Jump: {max_jump:.4}"));
                                    if ui.small_button("Reset").clicked() {
                                        audio.diagnostics.reset_max_splice_jump();
                                    }
                                });
                            } else {
                                ui.label("Audio output inactive.");
                            }

                            ui.separator();
                            ui.label(egui::RichText::new("SCRATCH / FAULT TEST").strong().size(11.5));
                            ui.horizontal(|ui| {
                                if ui.small_button("+2 Bad (Conceal)").clicked() {
                                    let mut d = self.drive.lock();
                                    let lba = d.current_lba + 75;
                                    d.inject_fault_range(lba, 2);
                                }
                                if ui.small_button("+6 Bad (Cluster)").clicked() {
                                    let mut d = self.drive.lock();
                                    let lba = d.current_lba + 75;
                                    d.inject_fault_range(lba, 6);
                                }
                            });
                            ui.horizontal(|ui| {
                                if ui.small_button("+80 Dead Patch (Skip)").clicked() {
                                    let mut d = self.drive.lock();
                                    let lba = d.current_lba + 75;
                                    d.inject_fault_range(lba, 80);
                                }
                                if ui.small_button("Clear Faults").clicked() {
                                    self.drive.lock().clear_faults();
                                }
                            });
                        }
                    });
                });
        }

        // TOC, Subchannel & ISO File Browser (Left Side)
        if self.show_toc_sub {
            egui::SidePanel::left("toc_sub_panel")
                .default_width(310.0)
                .frame(egui::Frame::none().fill(pal.panel).inner_margin(10.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.toc_tab, TocTab::TocSub, "TOC & SUB");
                        ui.selectable_value(
                            &mut self.toc_tab,
                            TocTab::IsoFiles,
                            format!("FILES ({})", self.iso_entries.len()),
                        );
                    });
                    ui.separator();

                    match self.toc_tab {
                        TocTab::TocSub => {
                            let toc_opt = self.drive.lock().active_toc.clone();
                            if let Some(toc) = toc_opt {
                                ui.label(format!("Format: {}", toc.format_name));
                                if let Some(title) = &toc.title {
                                    ui.label(format!("Title: {title}"));
                                }
                                ui.add_space(4.0);
                                egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                                    for trk in &toc.tracks {
                                        let is_cur = telemetry.track == trk.number;
                                        let label = format!(
                                            "T{:02}  {:<10}  {}  ({}){}",
                                            trk.number,
                                            trk.mode.short_label(),
                                            Msf::from_lba(trk.start_lba),
                                            trk.duration_msf(),
                                            if trk.flags.pre_emphasis { " [PRE]" } else { "" }
                                        );
                                        if ui.selectable_label(is_cur, egui::RichText::new(label).monospace().size(11.5)).clicked() {
                                            self.drive.lock().seek_lba(trk.start_lba);
                                        }
                                    }
                                });
                            } else {
                                ui.label("No TOC loaded.");
                            }

                            ui.separator();
                            ui.label(egui::RichText::new("LIVE Q-SUBCHANNEL").strong().size(11.5));
                            if let Some(q) = telemetry.sub_q {
                                ui.monospace(format!(
                                    "Source: {}",
                                    if telemetry.has_raw_subchannel { "RAW .SUB/ARCHIVAL" } else { "SYNTHESIZED Q" }
                                ));
                                ui.monospace(format!("Track {:02}  Index {:02}  CRC: {}", q.track, q.index, if q.crc_valid { "OK" } else { "BAD" }));
                                ui.monospace(format!("Rel MSF: {}  Abs MSF: {}", q.rel_msf, q.abs_msf));
                                ui.monospace(format!(
                                    "Ctrl: 0x{:X} (Data:{} Pre:{} Copy:{})",
                                    q.control,
                                    q.is_data(),
                                    q.pre_emphasis(),
                                    q.copy_permitted()
                                ));
                                ui.monospace(format!(
                                    "Bad Sectors: {} (consec: {})",
                                    telemetry.total_bad_sectors, telemetry.consecutive_bad_sectors
                                ));
                            } else {
                                ui.monospace("No subchannel frame.");
                            }
                        }
                        TocTab::IsoFiles => {
                            if self.iso_entries.is_empty() {
                                ui.label("No ISO-9660 filesystem detected on this disc.");
                            } else {
                                egui::ScrollArea::vertical().show(ui, |ui| {
                                    for entry in &self.iso_entries {
                                        let kind = if entry.is_dir { "<DIR>" } else { "FILE " };
                                        ui.monospace(format!(
                                            "{kind}  {:<22}  {} KB",
                                            entry.name,
                                            entry.size_bytes.div_ceil(1024)
                                        ));
                                    }
                                });
                            }
                        }
                    }
                });
        }

        // Center DISPLAY Viewport (Spinning Disc + Transport + CD+G)
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(pal.bg).inner_margin(10.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("DISPLAY").color(pal.muted_text).monospace());
                    if !self.selected_path.is_empty() || telemetry.atip.is_some() {
                        ui.label(
                            egui::RichText::new(format!(" [{}]", telemetry.book_type.badge()))
                                .color(pal.accent)
                                .monospace(),
                        );
                    }
                    if let Some(atip) = &telemetry.atip {
                        ui.label(
                            egui::RichText::new(format!(
                                " [{}: {} | {:.0} MB free]",
                                atip.media_type.label(),
                                atip.state.label(),
                                atip.free_mb()
                            ))
                            .color(pal.amber_text)
                            .monospace(),
                        );
                    }
                    if telemetry.hotswapped {
                        ui.label(egui::RichText::new(" [HOTSWAPPED]").color(pal.amber_text).monospace());
                    }
                    if telemetry.is_data_track {
                        ui.label(egui::RichText::new(" [DATA TRACK]").color(pal.accent).monospace());
                    }
                    if telemetry.de_emphasis_active {
                        ui.label(egui::RichText::new(" [DE-EMPHASIS]").color(pal.green_text).monospace());
                    }
                    if let Some(detail) = &telemetry.status_detail {
                        ui.label(egui::RichText::new(format!(" [{detail}]")).color(pal.red_text).monospace());
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let status_color = match telemetry.state {
                            DriveState::Playing => pal.green_text,
                            DriveState::SpinningUp
                            | DriveState::Locking
                            | DriveState::ReadingToc
                            | DriveState::Seeking
                            | DriveState::SeekingRecovery => pal.amber_text,
                            DriveState::Paused => pal.accent,
                            DriveState::Error | DriveState::ForeignDiscReject => pal.red_text,
                            DriveState::Standby | DriveState::Stopped => pal.muted_text,
                        };
                        ui.label(
                            egui::RichText::new(format!("○ {}", telemetry.state.label()))
                                .color(status_color)
                                .monospace(),
                        );
                    });
                });

                let avail = ui.available_rect_before_wrap();
                let disc_rect = Rect::from_min_max(
                    avail.min,
                    egui::pos2(avail.max.x, (avail.max.y - 54.0).max(avail.min.y + 80.0)),
                );

                let (has_disc, total_sectors) = {
                    let d = self.drive.lock();
                    (
                        d.active_toc.is_some(),
                        d.active_toc.as_ref().map(|t| t.total_sectors).unwrap_or(1),
                    )
                };
                let progress = telemetry.current_lba as f32 / total_sectors.max(1) as f32;
                paint_spinning_disc(
                    ui,
                    disc_rect,
                    self.disc_angle,
                    has_disc,
                    progress,
                    telemetry.hotswapped,
                );

                // Optional CD+G overlay
                if self.show_cdg {
                    let mut d = self.drive.lock();
                    if d.cdg.dirty {
                        d.cdg.render_rgba(&mut self.cdg_rgba);
                        d.cdg.dirty = false;
                        let img = egui::ColorImage::from_rgba_unmultiplied(
                            [CDG_WIDTH, CDG_HEIGHT],
                            &self.cdg_rgba,
                        );
                        self.cdg_texture = Some(ctx.load_texture(
                            "cdg_fb",
                            img,
                            egui::TextureOptions::NEAREST,
                        ));
                    }
                    drop(d);
                    if let Some(tex) = &self.cdg_texture {
                        egui::Window::new("CD+G Graphics").show(ctx, |ui| {
                            ui.image((tex.id(), egui::vec2(CDG_WIDTH as f32, CDG_HEIGHT as f32)));
                        });
                    }
                }

                // Bottom-right LBA / RPM readout + Transport Scrub Bar
                ui.allocate_new_ui(
                    egui::UiBuilder::new().max_rect(Rect::from_min_max(
                        egui::pos2(avail.min.x, disc_rect.max.y),
                        avail.max,
                    )),
                    |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("⏮").clicked() {
                                self.drive.lock().jump_track(-1);
                            }
                            if ui.button("⏭").clicked() {
                                self.drive.lock().jump_track(1);
                            }
                            let pregap_sign = if telemetry.in_pregap { "-" } else { " " };
                            ui.monospace(format!(
                                "T{:02}.{:02}  {}{}",
                                telemetry.track, telemetry.index, pregap_sign, telemetry.rel_msf
                            ));

                            let mut lba = telemetry.current_lba;
                            let max_lba = (total_sectors - 1).max(1);
                            if ui
                                .add(
                                    egui::Slider::new(&mut lba, 0..=max_lba)
                                        .show_value(false),
                                )
                                .changed()
                            {
                                self.drive.lock().seek_lba(lba);
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.monospace(format!(
                                    "LBA {} | {} | {:.1}x | {:.0} RPM",
                                    telemetry.current_lba,
                                    telemetry.abs_msf,
                                    telemetry.effective_speed_x,
                                    telemetry.spin_rpm
                                ));
                            });
                        });
                    },
                );
            });

        if self.show_about {
            egui::Window::new("About 780Emu")
                .open(&mut self.show_about)
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.label("780Emu — Optical CD Drive Emulator & Simulator (Red / Yellow / Orange Book)");
                    ui.label("Supports full archival & partial metadata CD dumps, hotswap TOC preservation,");
                    ui.label("50/15 µs de-emphasis, HTOA/pregaps, data-track PCM, CD+G, and emulator IPC.");
                });
        }
    }
}

use egui::Rect;
