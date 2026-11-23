use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::config::{
    config_permission_hint, gui_permission_banner_from_hint, ConfigUpdateError, CpuAdjustConfig,
};
use crate::server::{file_mtime_ms, paths_match, SystemSnapshot};
use crate::smu::validate_config_topology;

use super::canvas::{
    Framebuffer, BASE_WIN_H, BASE_WIN_W, COL_BG_INPUT, COL_BORDER, COL_TEXT_MAIN,
};

#[inline]
pub fn safe_clamp_i32(val: i32, bound_a: i32, bound_b: i32) -> i32 {
    let lo = bound_a.min(bound_b);
    let hi = bound_a.max(bound_b);
    val.clamp(lo, hi)
}

#[inline]
pub fn safe_clamp_u32(val: u32, bound_a: u32, bound_b: u32) -> u32 {
    let lo = bound_a.min(bound_b);
    let hi = bound_a.max(bound_b);
    val.clamp(lo, hi)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveTab {
    Dashboard,
    LimitsAndPresets,
    AmdPstate,
    SmuAdvanced,
    IgpuDpm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuiEffect {
    None,
    SavedConfig,
    RefreshNow,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirtyFields {
    pub core_offsets: bool,
    pub all_co_dirty: bool,
    pub co_reset_to_bios: bool,
    pub dirty_cores: BTreeSet<usize>,
    pub tctl_max: bool,
    pub ppt: bool,
    pub tdc: bool,
    pub edc: bool,
    pub gfx_co: bool,
    pub pbo_scalar: bool,
    pub tdc_soc: bool,
    pub edc_soc: bool,
    pub prochot_ramp: bool,
    pub min_freq: bool,
    pub max_freq: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ClickRegion {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub action: UiAction,
}

#[derive(Clone, Copy, Debug)]
pub enum UiAction {
    SelectTab(ActiveTab),
    ToggleSetupGuide,
    ToggleCo,
    ToggleCoreCo(usize),
    StepCore(usize, i16),
    CoreSlider(usize),
    StepAllCores(i16),
    AllCoresSlider,
    ToggleTctlMax,
    StepTctlMax(i32),
    TctlSlider,
    TogglePpt,
    PptSlider,
    ToggleTdc,
    TdcSlider,
    ToggleEdc,
    EdcSlider,
    ToggleGfxCo,
    StepGfxCo(i16),
    GfxCoSlider,
    SetPboScalar(u32),
    ToggleTdcSoc,
    TdcSocSlider,
    ToggleEdcSoc,
    EdcSocSlider,
    ToggleProchotRamp,
    ProchotRampSlider,
    SetEpp(&'static str),
    ResetEpp,
    SetGovernor(&'static str),
    ResetGovernor,
    ToggleCpuBoost,
    ResetCpuBoost,
    ToggleDynamicEpp,
    ResetDynamicEpp,
    ToggleMinFreq,
    PstateMinFreqSlider,
    ToggleMaxFreq,
    PstateMaxFreqSlider,
    SetIgpuDpm(&'static str),
    ResetIgpuDpm,
    Preset(&'static str),
    ApplyAndSave,
    ReloadLive,
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

pub struct NativeGuiState {
    pub tab: ActiveTab,
    pub show_setup_guide: bool,
    pub config_path: PathBuf,
    pub cpu_dir: PathBuf,
    pub last_saved_mtime_ms: u64,
    pub pre_save_daemon_mtime_ms: u64,
    pub last_save_at: Option<Instant>,
    pub pending_force_reset: bool,
    pub snap: SystemSnapshot,
    pub staged_co_set: bool,
    pub staged_offsets: Vec<Option<i16>>,
    pub staged_all_co: i16,
    pub staged_tctl_max: Option<u32>,
    pub staged_ppt: Option<u32>,
    pub staged_tdc: Option<u32>,
    pub staged_edc: Option<u32>,
    pub staged_gfx_co: Option<i16>,
    pub staged_pbo_scalar: Option<u32>,
    pub staged_tdc_soc: Option<u32>,
    pub staged_edc_soc: Option<u32>,
    pub staged_prochot_ramp: Option<u32>,
    pub staged_min_freq_mhz: Option<u32>,
    pub staged_max_freq_mhz: Option<u32>,
    pub dirty: DirtyFields,
    pub has_staged_edits: bool,
    pub sticky_local_error: Option<String>,
    pub status_banner: String,
    pub status_is_err: bool,
    pub regions: Vec<ClickRegion>,
    pub dragging_slider: Option<(UiAction, i32, i32)>,
    pub font_zoom: f32,
}

impl NativeGuiState {
    fn resolve_seed_config(snap: &SystemSnapshot, config_path: &std::path::Path) -> CpuAdjustConfig {
        if snap.from_daemon && !paths_match(&snap.config_path, config_path) {
            if config_path.exists() {
                if let Ok(local_cfg) = CpuAdjustConfig::load_from_path(config_path) {
                    return local_cfg;
                }
            }
            return CpuAdjustConfig::default();
        }
        snap.config.clone()
    }

    pub fn from_snapshot_with_paths(
        mut snap: SystemSnapshot,
        config_path: PathBuf,
        cpu_dir: PathBuf,
    ) -> Self {
        let seed_cfg = Self::resolve_seed_config(&snap, &config_path);
        if snap.from_daemon && !paths_match(&snap.config_path, &config_path) {
            snap.config = seed_cfg.clone();
        }
        let num_cores = snap.cores.len().max(1);
        let staged_co_set = seed_cfg.has_any_co();
        let mut staged_offsets = vec![None; num_cores];
        for (i, slot) in staged_offsets.iter_mut().enumerate() {
            *slot = seed_cfg.effective_core_offset(i);
        }
        let staged_all_co = seed_cfg
            .all_core_offset
            .or_else(|| staged_offsets.iter().flatten().copied().next())
            .unwrap_or(0);
        let staged_tctl_max = seed_cfg.tctl_max_c;
        let staged_ppt = seed_cfg.ppt_limit_w;
        let staged_tdc = seed_cfg.tdc_limit_a;
        let staged_edc = seed_cfg.edc_limit_a;
        let staged_gfx_co = seed_cfg.gfx_co_margin;
        let staged_pbo_scalar = seed_cfg.pbo_scalar.map(|s| s.clamp(1, 10));
        let staged_tdc_soc = seed_cfg.tdc_soc_limit_a;
        let staged_edc_soc = seed_cfg.edc_soc_limit_a;
        let staged_prochot_ramp = seed_cfg.prochot_ramp_ms;
        let staged_min_freq_mhz = seed_cfg.scaling_min_freq_mhz;
        let staged_max_freq_mhz = seed_cfg.scaling_max_freq_mhz;

        let last_saved_mtime_ms = file_mtime_ms(&config_path);
        let (apply_code, mut status_banner) = snap.apply_state_summary(last_saved_mtime_ms);
        let mut status_is_err = apply_code == "error";
        if snap.from_daemon && !paths_match(&snap.config_path, &config_path) {
            status_banner = format!(
                "Warning: daemon watches {}, you are editing {}",
                snap.config_path.display(),
                config_path.display()
            );
            status_is_err = true;
        }

        let pending_force_reset =
            config_path.exists() && CpuAdjustConfig::load_from_path(&config_path).is_err();

        Self {
            tab: ActiveTab::Dashboard,
            show_setup_guide: false,
            config_path,
            cpu_dir,
            last_saved_mtime_ms,
            pre_save_daemon_mtime_ms: snap.config_mtime_ms,
            last_save_at: None,
            pending_force_reset,
            snap,
            staged_co_set,
            staged_offsets,
            staged_all_co,
            staged_tctl_max,
            staged_ppt,
            staged_tdc,
            staged_edc,
            staged_gfx_co,
            staged_pbo_scalar,
            staged_tdc_soc,
            staged_edc_soc,
            staged_prochot_ramp,
            staged_min_freq_mhz,
            staged_max_freq_mhz,
            dirty: DirtyFields::default(),
            has_staged_edits: false,
            sticky_local_error: None,
            status_banner,
            status_is_err,
            regions: Vec::with_capacity(80),
            dragging_slider: None,
            font_zoom: 1.0,
        }
    }

    pub fn sync_from_snapshot(&mut self, mut snap: SystemSnapshot) {
        // Resize staged_offsets strictly to the current snapshot's core count (allowing shrinking
        // from placeholder 8 cores down to 6 cores on 6-core parts, finding #33).
        let num_cores = snap.cores.len().max(1);
        if self.staged_offsets.len() != num_cores {
            self.staged_offsets.resize(num_cores, None);
        }

        let daemon_path_matches =
            !snap.from_daemon || paths_match(&snap.config_path, &self.config_path);

        // Bounded stale-snapshot protection (#29, #30):
        // After a local save, ignore pre-save daemon snapshots ONLY while the daemon's reported
        // `config_mtime_ms` has not yet changed from `pre_save_daemon_mtime_ms` and <3s have elapsed.
        // As soon as the daemon loads a different mtime (even if older due to `cp -p` or clock step)
        // or 3s elapse, clear the guard.
        let daemon_snapshot_is_stale = if snap.from_daemon && daemon_path_matches {
            if let Some(saved_at) = self.last_save_at {
                if saved_at.elapsed() < Duration::from_secs(3)
                    && snap.config_mtime_ms == self.pre_save_daemon_mtime_ms
                    && snap.config_mtime_ms != self.last_saved_mtime_ms
                {
                    true
                } else {
                    self.last_save_at = None;
                    false
                }
            } else {
                false
            }
        } else {
            self.last_save_at = None;
            false
        };

        if daemon_snapshot_is_stale {
            // Preserve the locally saved config and mtime on `snap` while waiting for the daemon's
            // 1s poll so immediate toggles or `ReloadLive` never read pre-save values (#29).
            snap.config = self.snap.config.clone();
            snap.config_mtime_ms = self.last_saved_mtime_ms;
        } else if !daemon_path_matches {
            snap.config = Self::resolve_seed_config(&snap, &self.config_path);
        }

        if !self.has_staged_edits && !daemon_snapshot_is_stale {
            let seed_cfg = &snap.config;
            self.staged_co_set = seed_cfg.has_any_co();
            for i in 0..num_cores {
                self.staged_offsets[i] = seed_cfg.effective_core_offset(i);
            }
            self.staged_all_co = seed_cfg
                .all_core_offset
                .or_else(|| self.staged_offsets.iter().flatten().copied().next())
                .unwrap_or(0);
            self.staged_tctl_max = seed_cfg.tctl_max_c;
            self.staged_ppt = seed_cfg.ppt_limit_w;
            self.staged_tdc = seed_cfg.tdc_limit_a;
            self.staged_edc = seed_cfg.edc_limit_a;
            self.staged_gfx_co = seed_cfg.gfx_co_margin;
            self.staged_pbo_scalar = seed_cfg.pbo_scalar.map(|s| s.clamp(1, 10));
            self.staged_tdc_soc = seed_cfg.tdc_soc_limit_a;
            self.staged_edc_soc = seed_cfg.edc_soc_limit_a;
            self.staged_prochot_ramp = seed_cfg.prochot_ramp_ms;
            self.staged_min_freq_mhz = seed_cfg.scaling_min_freq_mhz;
            self.staged_max_freq_mhz = seed_cfg.scaling_max_freq_mhz;
            let disk_mtime = file_mtime_ms(&self.config_path);
            if disk_mtime > 0 {
                self.last_saved_mtime_ms = disk_mtime;
            } else if snap.config_mtime_ms > 0 {
                self.last_saved_mtime_ms = snap.config_mtime_ms;
            }
        }

        // Keep top-bar badge and bottom status banner consistent (#28).
        if let Some(ref local_err) = self.sticky_local_error {
            self.status_banner = local_err.clone();
            self.status_is_err = true;
        } else if snap.from_daemon && !daemon_path_matches {
            self.status_banner = format!(
                "Warning: daemon watches {}, you are editing {}",
                snap.config_path.display(),
                self.config_path.display()
            );
            self.status_is_err = true;
        } else if daemon_snapshot_is_stale {
            self.status_banner = format!(
                "Saved to {} — waiting for daemon mtime poll (~1s)...",
                self.config_path.display()
            );
            self.status_is_err = false;
        } else {
            let (code, summary) = snap.apply_state_summary(self.last_saved_mtime_ms);
            self.status_banner = summary;
            self.status_is_err = code == "error";
        }

        self.snap = snap;
    }

    pub(crate) fn sync_staged_from_config(&mut self, cfg: &CpuAdjustConfig) {
        let num_cores = self.snap.cores.len().max(1);
        self.staged_offsets.resize(num_cores, None);
        self.staged_co_set = cfg.has_any_co();
        for i in 0..num_cores {
            self.staged_offsets[i] = cfg.effective_core_offset(i);
        }
        self.staged_all_co = cfg
            .all_core_offset
            .or_else(|| self.staged_offsets.iter().flatten().copied().next())
            .unwrap_or(0);
        self.staged_tctl_max = cfg.tctl_max_c;
        self.staged_ppt = cfg.ppt_limit_w;
        self.staged_tdc = cfg.tdc_limit_a;
        self.staged_edc = cfg.edc_limit_a;
        self.staged_gfx_co = cfg.gfx_co_margin;
        self.staged_pbo_scalar = cfg.pbo_scalar;
        self.staged_tdc_soc = cfg.tdc_soc_limit_a;
        self.staged_edc_soc = cfg.edc_soc_limit_a;
        self.staged_prochot_ramp = cfg.prochot_ramp_ms;
        self.staged_min_freq_mhz = cfg.scaling_min_freq_mhz;
        self.staged_max_freq_mhz = cfg.scaling_max_freq_mhz;
    }

    pub fn per_core_co_supported(&self) -> bool {
        !self.cpu_dir.exists()
            || crate::smu::validate_per_core_co_topology_from(&self.cpu_dir).is_ok()
    }

    fn set_all_core_only_notice(&mut self) {
        self.sticky_local_error = None;
        self.status_banner =
            "This CPU has partially fused CCDs (6C/CCD) — use the 'All Cores' Curve Optimizer control above (per-core CO requires 8 cores/CCD)."
                .to_string();
        self.status_is_err = false;
    }

    fn detected_cpu_model(&self) -> Option<String> {
        let name = self.snap.cpu_name.trim();
        if name.is_empty() || name == "AMD Ryzen Series" || name == "AMD Ryzen 7000 Series" {
            None
        } else {
            Some(name.to_string())
        }
    }

    pub fn modify_config<F>(&mut self, description: &str, mutate: F) -> GuiEffect
    where
        F: FnOnce(&mut CpuAdjustConfig) -> Result<(), String>,
    {
        let detected_cpu = self.detected_cpu_model();
        let cpu_dir = self.cpu_dir.clone();
        match CpuAdjustConfig::update_file_detailed(&self.config_path, |cfg| {
            if let Some(ref cpu) = detected_cpu {
                CpuAdjustConfig::reset_if_foreign_cpu(cfg, cpu, &cpu_dir);
            }
            mutate(cfg)
        }) {
            Ok(saved_cfg) => {
                let mtime = file_mtime_ms(&self.config_path);
                self.pre_save_daemon_mtime_ms = self.snap.config_mtime_ms;
                self.last_save_at = Some(Instant::now());
                self.last_saved_mtime_ms = mtime;
                self.snap.config = saved_cfg;
                self.snap.config_mtime_ms = mtime;
                self.sticky_local_error = None;
                self.pending_force_reset = false;
                if self.snap.from_daemon {
                    if !paths_match(&self.snap.config_path, &self.config_path) {
                        self.status_banner = format!(
                            "Warning: daemon watches {}, you are editing {}",
                            self.snap.config_path.display(),
                            self.config_path.display()
                        );
                        self.status_is_err = true;
                    } else {
                        self.status_banner = format!(
                            "Saved {} to {} — waiting for daemon to apply...",
                            description,
                            self.config_path.display()
                        );
                        self.status_is_err = false;
                    }
                } else if crate::smu::is_effective_root() {
                    self.status_banner = format!(
                        "Saved {} to {} — applying directly as root...",
                        description,
                        self.config_path.display()
                    );
                    self.status_is_err = false;
                } else {
                    self.status_banner = format!(
                        "Daemon not running — {} saved to {} and will apply when the service starts",
                        description,
                        self.config_path.display()
                    );
                    self.status_is_err = false;
                }
                GuiEffect::SavedConfig
            }
            Err(ConfigUpdateError::DamagedExistingConfig(e)) => {
                self.pending_force_reset = true;
                self.status_banner = format!(
                    "Config file is damaged ({}). Click 'BIOS / Firmware Defaults (Stock)' on Limits & Presets to confirm replacing it.",
                    e
                );
                self.sticky_local_error = Some(self.status_banner.clone());
                self.status_is_err = true;
                GuiEffect::None
            }
            Err(ConfigUpdateError::Other(e)) => {
                if e.contains("Permission denied")
                    || e.contains("os error 13")
                    || e.contains("cpu-adjust")
                    || e.contains("Log out and back in")
                {
                    let hint = if e.contains("Permission denied writing")
                        || e.contains("You're in the 'cpu-adjust' group")
                        || e.contains("Log out and back in")
                    {
                        e
                    } else {
                        config_permission_hint(&self.config_path)
                    };
                    self.status_banner = gui_permission_banner_from_hint(&hint);
                } else {
                    self.status_banner = format!("Failed to save config: {}", e);
                }
                self.sticky_local_error = Some(self.status_banner.clone());
                self.status_is_err = true;
                GuiEffect::None
            }
        }
    }

    #[inline]
    pub fn layout_scale(fb: &Framebuffer) -> f32 {
        let sx = fb.width as f32 / (BASE_WIN_W as f32);
        let sy = fb.height as f32 / (BASE_WIN_H as f32);
        sx.min(sy).max(0.55)
    }

    /// Returns `true` when a core's live CO readback differs from its effective/staged CO value:
    /// - If `effective_co_opt` is `Some(target)`, returns `live_co_opt != Some(target)`.
    /// - If `effective_co_opt` is `None` (unset), returns `live_co_opt.unwrap_or(0) != 0` so cores
    ///   retaining a non-zero offset after an un-baselined unset are visually flagged (#1).
    pub fn core_live_differs_from_effective(
        live_co_opt: Option<i16>,
        effective_co_opt: Option<i16>,
    ) -> bool {
        match effective_co_opt {
            Some(target) => live_co_opt != Some(target),
            None => live_co_opt.unwrap_or(0) != 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_slider(
        &mut self,
        fb: &mut Framebuffer,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        val: i32,
        min_v: i32,
        max_v: i32,
        accent: u32,
        s: f32,
        action: UiAction,
    ) {
        let sc = |v: i32| ((v as f32) * s).round() as i32;
        let track_h = sc(8).max(4);
        let track_y = y + (h - track_h) / 2;
        let bdr = (s.round() as i32).max(1);
        fb.fill_rect(x, track_y, w, track_h, COL_BG_INPUT);
        fb.stroke_rect_thick(x, track_y, w, track_h, bdr, COL_BORDER);
        let lo = min_v.min(max_v);
        let hi = min_v.max(max_v);
        let clamped = safe_clamp_i32(val, lo, hi);
        let ratio = (clamped - lo) as f32 / ((hi - lo).max(1) as f32);
        let fill_w = ((w as f32) * ratio).round() as i32;
        fb.fill_rect(x, track_y, fill_w, track_h, accent);
        let knob_w = sc(12).max(6);
        let knob_h = (h - sc(4)).max(track_h + 4);
        let knob_y = y + (h - knob_h) / 2;
        let knob_x = safe_clamp_i32(x + fill_w - knob_w / 2, x, (x + w - knob_w).max(x));
        fb.fill_rect(knob_x, knob_y, knob_w, knob_h, COL_TEXT_MAIN);
        self.regions.push(ClickRegion {
            x,
            y,
            w,
            h,
            action,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_button_scaled(
        &mut self,
        fb: &mut Framebuffer,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        label: &str,
        font_px: f64,
        bg: u32,
        border: u32,
        text_col: u32,
        s: f32,
        action: UiAction,
    ) {
        let bdr = (s.round() as i32).max(1);
        fb.draw_card_thick(x, y, w, h, bg, border, bdr);
        let pad = ((6.0 * s as f64).round() as i32).max(4);
        let max_tw = (w - 2 * pad).max(6);
        let w0 = fb.measure_text_px(label, font_px, true, false);
        let eff_px = if w0 > max_tw {
            (font_px * (max_tw as f64) / (w0.max(1) as f64)).max(8.5)
        } else {
            font_px
        };
        let text_w = fb.measure_text_px(label, eff_px, true, false).min(max_tw);
        let tx = x + ((w - text_w) / 2).max(pad);
        let ty = y + ((h as f64 - eff_px) / 2.0).round() as i32;
        fb.draw_text_fit(tx, ty, max_tw, label, text_col, eff_px, 8.5, true, false);
        self.regions.push(ClickRegion {
            x,
            y,
            w,
            h,
            action,
        });
    }

    pub fn apply_slider_drag(&mut self, action: UiAction, mouse_x: i32, sx: i32, sw: i32) {
        let ratio = ((mouse_x - sx) as f32 / (sw.max(1) as f32)).clamp(0.0, 1.0);
        match action {
            UiAction::CoreSlider(idx) => {
                if !self.per_core_co_supported() {
                    self.set_all_core_only_notice();
                    return;
                }
                let v = (-50.0 + ratio * 60.0).round() as i16;
                if idx < self.staged_offsets.len() {
                    self.staged_offsets[idx] = Some(v.clamp(-50, 10));
                    self.dirty.dirty_cores.insert(idx);
                }
                self.staged_co_set = true;
                self.dirty.core_offsets = true;
                self.has_staged_edits = true;
            }
            UiAction::AllCoresSlider => {
                let v = (-50.0 + ratio * 60.0).round() as i16;
                let clamped = v.clamp(-50, 10);
                self.staged_all_co = clamped;
                self.staged_offsets.fill(Some(clamped));
                self.staged_co_set = true;
                self.dirty.all_co_dirty = true;
                self.dirty.dirty_cores.clear();
                self.dirty.co_reset_to_bios = false;
                self.dirty.core_offsets = true;
                self.has_staged_edits = true;
            }
            UiAction::TctlSlider => {
                let v = (45.0 + ratio * 50.0).round() as u32;
                self.staged_tctl_max = Some(v.clamp(45, 95));
                self.dirty.tctl_max = true;
                self.has_staged_edits = true;
            }
            UiAction::PptSlider => {
                let v = (35.0 + ratio * 195.0).round() as u32;
                self.staged_ppt = Some(v.clamp(35, 230));
                self.dirty.ppt = true;
                self.has_staged_edits = true;
            }
            UiAction::TdcSlider => {
                let v = (20.0 + ratio * 160.0).round() as u32;
                self.staged_tdc = Some(v.clamp(20, 180));
                self.dirty.tdc = true;
                self.has_staged_edits = true;
            }
            UiAction::EdcSlider => {
                let v = (30.0 + ratio * 220.0).round() as u32;
                self.staged_edc = Some(v.clamp(30, 250));
                self.dirty.edc = true;
                self.has_staged_edits = true;
            }
            UiAction::GfxCoSlider => {
                let v = (-30.0 + ratio * 40.0).round() as i16;
                self.staged_gfx_co = Some(v.clamp(-30, 10));
                self.dirty.gfx_co = true;
                self.has_staged_edits = true;
            }
            UiAction::TdcSocSlider => {
                let v = (10.0 + ratio * 70.0).round() as u32;
                self.staged_tdc_soc = Some(v.clamp(10, 80));
                self.dirty.tdc_soc = true;
                self.has_staged_edits = true;
            }
            UiAction::EdcSocSlider => {
                let v = (15.0 + ratio * 105.0).round() as u32;
                self.staged_edc_soc = Some(v.clamp(15, 120));
                self.dirty.edc_soc = true;
                self.has_staged_edits = true;
            }
            UiAction::ProchotRampSlider => {
                let v = (1.0 + ratio * 99.0).round() as u32;
                self.staged_prochot_ramp = Some(v.clamp(1, 100));
                self.dirty.prochot_ramp = true;
                self.has_staged_edits = true;
            }
            UiAction::PstateMinFreqSlider => {
                let hw_min = self.snap.pstate.cpuinfo_min_freq_mhz.max(400);
                let hw_max = if self.snap.pstate.cpuinfo_max_freq_mhz > 0 {
                    self.snap.pstate.cpuinfo_max_freq_mhz.max(hw_min)
                } else {
                    5500.max(hw_min)
                };
                let v = ((hw_min as f32 + ratio * (hw_max - hw_min) as f32) / 25.0).round() as u32
                    * 25;
                let max_cap = self.staged_max_freq_mhz.unwrap_or(hw_max);
                self.staged_min_freq_mhz = Some(safe_clamp_u32(v, hw_min, max_cap));
                self.dirty.min_freq = true;
                self.has_staged_edits = true;
            }
            UiAction::PstateMaxFreqSlider => {
                let hw_min = self.snap.pstate.cpuinfo_min_freq_mhz.max(400);
                let hw_max = if self.snap.pstate.cpuinfo_max_freq_mhz > 0 {
                    self.snap.pstate.cpuinfo_max_freq_mhz.max(hw_min)
                } else {
                    5500.max(hw_min)
                };
                let v = ((hw_min as f32 + ratio * (hw_max - hw_min) as f32) / 25.0).round() as u32
                    * 25;
                let min_floor = self.staged_min_freq_mhz.unwrap_or(hw_min);
                self.staged_max_freq_mhz = Some(safe_clamp_u32(v, min_floor, hw_max));
                self.dirty.max_freq = true;
                self.has_staged_edits = true;
            }
            _ => {}
        }
    }

    pub fn handle_click(&mut self, mx: i32, my: i32) -> GuiEffect {
        let mut hit = None;
        for reg in &self.regions {
            if mx >= reg.x && mx <= reg.x + reg.w && my >= reg.y && my <= reg.y + reg.h {
                hit = Some(*reg);
                break;
            }
        }
        let Some(reg) = hit else {
            return GuiEffect::None;
        };
        if matches!(reg.action, UiAction::CoreSlider(_)) && !self.per_core_co_supported() {
            self.set_all_core_only_notice();
            return GuiEffect::None;
        }
        if matches!(
            reg.action,
            UiAction::CoreSlider(_)
                | UiAction::AllCoresSlider
                | UiAction::TctlSlider
                | UiAction::PptSlider
                | UiAction::TdcSlider
                | UiAction::EdcSlider
                | UiAction::GfxCoSlider
                | UiAction::TdcSocSlider
                | UiAction::EdcSocSlider
                | UiAction::ProchotRampSlider
                | UiAction::PstateMinFreqSlider
                | UiAction::PstateMaxFreqSlider
        ) {
            self.dragging_slider = Some((reg.action, reg.x, reg.w));
            self.apply_slider_drag(reg.action, mx, reg.x, reg.w);
            return GuiEffect::None;
        }
        self.trigger_action(reg.action)
    }

    pub fn trigger_action(&mut self, action: UiAction) -> GuiEffect {
        match action {
            UiAction::SelectTab(t) => {
                self.tab = t;
                self.show_setup_guide = false;
                GuiEffect::None
            }
            UiAction::ToggleSetupGuide => {
                self.show_setup_guide = !self.show_setup_guide;
                GuiEffect::None
            }
            UiAction::ToggleCo => {
                if self.staged_co_set {
                    self.staged_co_set = false;
                    self.staged_offsets.fill(None);
                    self.dirty.co_reset_to_bios = true;
                    self.dirty.all_co_dirty = false;
                    self.dirty.dirty_cores.clear();
                    if !self.snap.boot_baseline_co_available {
                        self.status_banner =
                            "Staged all Curve Optimizer offsets unset (stops managing; current value stays active until reboot)"
                                .to_string();
                        self.status_is_err = false;
                    }
                } else {
                    self.staged_co_set = true;
                    let seed = self.staged_all_co.clamp(-50, 10);
                    self.staged_all_co = seed;
                    self.staged_offsets.fill(Some(seed));
                    self.dirty.all_co_dirty = true;
                    self.dirty.co_reset_to_bios = false;
                    self.dirty.dirty_cores.clear();
                }
                self.dirty.core_offsets = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleCoreCo(idx) => {
                if !self.per_core_co_supported() {
                    self.set_all_core_only_notice();
                    return GuiEffect::None;
                }
                if idx < self.staged_offsets.len() {
                    if self.staged_offsets[idx].is_some() {
                        self.staged_offsets[idx] = None;
                        self.dirty.dirty_cores.insert(idx);
                        self.staged_co_set = self.staged_offsets.iter().any(|o| o.is_some());
                        if self.dirty.all_co_dirty
                            || (!self.dirty.co_reset_to_bios
                                && self.snap.config.all_core_offset.is_some())
                        {
                            self.status_banner = if self.snap.boot_baseline_co_available {
                                format!(
                                    "Staged Core {} reset to BIOS default (excluded from all-core CO; saving converts remaining cores to per-core CO)",
                                    idx
                                )
                            } else {
                                format!(
                                    "Staged Core {} unset — stops managing; current value stays active until reboot (excluded from all-core CO; saving converts remaining cores to per-core CO)",
                                    idx
                                )
                            };
                            self.status_is_err = false;
                        } else if !self.snap.boot_baseline_co_available {
                            self.status_banner = format!(
                                "Staged Core {} Curve Optimizer unset (stops managing; current value stays active until reboot)",
                                idx
                            );
                            self.status_is_err = false;
                        }
                    } else {
                        let seed = self
                            .snap
                            .cores
                            .get(idx)
                            .and_then(|c| c.live_co_opt)
                            .unwrap_or(0)
                            .clamp(-50, 10);
                        self.staged_offsets[idx] = Some(seed);
                        self.dirty.dirty_cores.insert(idx);
                        self.staged_co_set = true;
                    }
                    self.dirty.core_offsets = true;
                    self.has_staged_edits = true;
                }
                GuiEffect::None
            }
            UiAction::StepCore(idx, delta) => {
                if !self.per_core_co_supported() {
                    self.set_all_core_only_notice();
                    return GuiEffect::None;
                }
                if idx < self.staged_offsets.len() {
                    let cur = self
                        .staged_offsets[idx]
                        .or_else(|| self.snap.cores.get(idx).and_then(|c| c.live_co_opt))
                        .unwrap_or(0);
                    self.staged_offsets[idx] = Some((cur + delta).clamp(-50, 10));
                    self.dirty.dirty_cores.insert(idx);
                }
                self.staged_co_set = true;
                self.dirty.core_offsets = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::StepAllCores(delta) => {
                let next = (self.staged_all_co + delta).clamp(-50, 10);
                self.staged_all_co = next;
                self.staged_offsets.fill(Some(next));
                self.staged_co_set = true;
                self.dirty.all_co_dirty = true;
                self.dirty.dirty_cores.clear();
                self.dirty.co_reset_to_bios = false;
                self.dirty.core_offsets = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleTctlMax => {
                self.staged_tctl_max = if self.staged_tctl_max.is_some() {
                    if !self.snap.boot_baseline_limits_available {
                        self.status_banner =
                            "Staged TctlMax unset (stops managing; current value stays active until reboot)"
                                .to_string();
                        self.status_is_err = false;
                    }
                    None
                } else {
                    let live = self
                        .snap
                        .pm_table
                        .as_ref()
                        .map(|p| p.tctl_limit_c.round() as u32)
                        .unwrap_or(0);
                    Some(if live > 0 { live.clamp(45, 95) } else { 45 })
                };
                self.dirty.tctl_max = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::StepTctlMax(delta) => {
                let live = self
                    .snap
                    .pm_table
                    .as_ref()
                    .map(|p| p.tctl_limit_c.round() as u32)
                    .unwrap_or(0);
                let seed = if live > 0 { live.clamp(45, 95) } else { 45 };
                let base = self.staged_tctl_max.unwrap_or(seed) as i32;
                self.staged_tctl_max = Some((base + delta).clamp(45, 95) as u32);
                self.dirty.tctl_max = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::TogglePpt => {
                self.staged_ppt = if self.staged_ppt.is_some() {
                    if !self.snap.boot_baseline_limits_available {
                        self.status_banner =
                            "Staged PPT unset (stops managing; current value stays active until reboot)"
                                .to_string();
                        self.status_is_err = false;
                    }
                    None
                } else {
                    let live = self
                        .snap
                        .pm_table
                        .as_ref()
                        .map(|p| p.ppt_limit_w.round() as u32)
                        .unwrap_or(0);
                    Some(if live > 0 { live.clamp(35, 230) } else { 35 })
                };
                self.dirty.ppt = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleTdc => {
                self.staged_tdc = if self.staged_tdc.is_some() {
                    if !self.snap.boot_baseline_limits_available {
                        self.status_banner =
                            "Staged TDC unset (stops managing; current value stays active until reboot)"
                                .to_string();
                        self.status_is_err = false;
                    }
                    None
                } else {
                    let live = self
                        .snap
                        .pm_table
                        .as_ref()
                        .map(|p| p.tdc_limit_a.round() as u32)
                        .unwrap_or(0);
                    Some(if live > 0 { live.clamp(20, 180) } else { 20 })
                };
                self.dirty.tdc = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleEdc => {
                self.staged_edc = if self.staged_edc.is_some() {
                    if !self.snap.boot_baseline_limits_available {
                        self.status_banner =
                            "Staged EDC unset (stops managing; current value stays active until reboot)"
                                .to_string();
                        self.status_is_err = false;
                    }
                    None
                } else {
                    let live = self
                        .snap
                        .pm_table
                        .as_ref()
                        .map(|p| p.edc_limit_a.round() as u32)
                        .unwrap_or(0);
                    Some(if live > 0 { live.clamp(30, 250) } else { 30 })
                };
                self.dirty.edc = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleGfxCo => {
                self.staged_gfx_co = if self.staged_gfx_co.is_some() {
                    None
                } else {
                    Some(self.snap.smu_adv.gfx_co_margin.unwrap_or(0).clamp(-30, 10))
                };
                self.dirty.gfx_co = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::StepGfxCo(delta) => {
                let cur = self
                    .staged_gfx_co
                    .or(self.snap.smu_adv.gfx_co_margin)
                    .unwrap_or(0);
                self.staged_gfx_co = Some((cur + delta).clamp(-30, 10));
                self.dirty.gfx_co = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::SetPboScalar(s) => {
                let clamped = s.clamp(1, 10);
                if self.staged_pbo_scalar == Some(clamped) {
                    self.staged_pbo_scalar = None;
                } else {
                    self.staged_pbo_scalar = Some(clamped);
                }
                self.dirty.pbo_scalar = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleTdcSoc => {
                self.staged_tdc_soc = if self.staged_tdc_soc.is_some() {
                    None
                } else {
                    Some(10)
                };
                self.dirty.tdc_soc = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleEdcSoc => {
                self.staged_edc_soc = if self.staged_edc_soc.is_some() {
                    None
                } else {
                    Some(15)
                };
                self.dirty.edc_soc = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleProchotRamp => {
                self.staged_prochot_ramp = if self.staged_prochot_ramp.is_some() {
                    None
                } else {
                    Some(1)
                };
                self.dirty.prochot_ramp = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleMinFreq => {
                let hw_min = self.snap.pstate.cpuinfo_min_freq_mhz.max(400);
                self.staged_min_freq_mhz = if self.staged_min_freq_mhz.is_some() {
                    None
                } else {
                    let live = self.snap.pstate.scaling_min_freq_mhz;
                    Some(if live > 0 { live.max(hw_min) } else { hw_min })
                };
                self.dirty.min_freq = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::ToggleMaxFreq => {
                let hw_min = self.snap.pstate.cpuinfo_min_freq_mhz.max(400);
                let hw_max = self.snap.pstate.cpuinfo_max_freq_mhz.max(hw_min);
                self.staged_max_freq_mhz = if self.staged_max_freq_mhz.is_some() {
                    None
                } else {
                    let live = self.snap.pstate.scaling_max_freq_mhz;
                    Some(if live > 0 {
                        live.max(hw_min).min(hw_max.max(live))
                    } else {
                        hw_min
                    })
                };
                self.dirty.max_freq = true;
                self.has_staged_edits = true;
                GuiEffect::None
            }
            UiAction::SetEpp(epp) => {
                let already_set = self.snap.config.pstate_epp.as_deref() == Some(epp);
                let next_val = if already_set {
                    None
                } else {
                    Some(epp.to_string())
                };
                let desc = if already_set {
                    "AMD P-State EPP unset (stops managing; current value stays active until reboot)"
                        .to_string()
                } else {
                    format!("AMD P-State EPP '{}'", epp)
                };
                let eff = self.modify_config(&desc, |cfg| {
                    cfg.pstate_epp = next_val.clone();
                    Ok(())
                });
                if eff == GuiEffect::SavedConfig && !already_set {
                    self.snap.pstate.epp = epp.to_string();
                }
                eff
            }
            UiAction::ResetEpp => self.modify_config(
                "AMD P-State EPP unset (stops managing; current value stays active until reboot)",
                |cfg| {
                    cfg.pstate_epp = None;
                    Ok(())
                },
            ),
            UiAction::SetGovernor(gov) => {
                let already_set = self.snap.config.pstate_governor.as_deref() == Some(gov);
                let next_val = if already_set {
                    None
                } else {
                    Some(gov.to_string())
                };
                let desc = if already_set {
                    "CPU scaling governor unset (stops managing; current value stays active until reboot)"
                        .to_string()
                } else {
                    format!("CPU scaling governor '{}'", gov)
                };
                let eff = self.modify_config(&desc, |cfg| {
                    cfg.pstate_governor = next_val.clone();
                    Ok(())
                });
                if eff == GuiEffect::SavedConfig && !already_set {
                    self.snap.pstate.scaling_governor = gov.to_string();
                }
                eff
            }
            UiAction::ResetGovernor => self.modify_config(
                "CPU scaling governor unset (stops managing; current value stays active until reboot)",
                |cfg| {
                    cfg.pstate_governor = None;
                    Ok(())
                },
            ),
            UiAction::ToggleCpuBoost => {
                let next = !self
                    .snap
                    .config
                    .cpu_boost
                    .or(self.snap.pstate.boost_enabled)
                    .unwrap_or(true);
                let eff = self.modify_config(
                    &format!(
                        "Core Performance Boost {}",
                        if next { "ON" } else { "OFF" }
                    ),
                    |cfg| {
                        cfg.cpu_boost = Some(next);
                        Ok(())
                    },
                );
                if eff == GuiEffect::SavedConfig {
                    self.snap.pstate.boost_enabled = Some(next);
                }
                eff
            }
            UiAction::ResetCpuBoost => self.modify_config(
                "Core Performance Boost unset (stops managing; current value stays active until reboot)",
                |cfg| {
                    cfg.cpu_boost = None;
                    Ok(())
                },
            ),
            UiAction::ToggleDynamicEpp => {
                let next = !self
                    .snap
                    .config
                    .dynamic_epp
                    .or(self.snap.pstate.dynamic_epp)
                    .unwrap_or(false);
                let eff = self.modify_config(
                    &format!("Dynamic EPP {}", if next { "ON" } else { "OFF" }),
                    |cfg| {
                        cfg.dynamic_epp = Some(next);
                        Ok(())
                    },
                );
                if eff == GuiEffect::SavedConfig {
                    self.snap.pstate.dynamic_epp = Some(next);
                }
                eff
            }
            UiAction::ResetDynamicEpp => self.modify_config(
                "Dynamic EPP unset (stops managing; current value stays active until reboot)",
                |cfg| {
                    cfg.dynamic_epp = None;
                    Ok(())
                },
            ),
            UiAction::SetIgpuDpm(level) => {
                let already_set = self.snap.config.igpu_dpm_level.as_deref() == Some(level);
                let next_val = if already_set {
                    None
                } else {
                    Some(level.to_string())
                };
                let desc = if already_set {
                    "iGPU DPM level unset (stops managing; current value stays active until reboot)"
                        .to_string()
                } else {
                    format!("iGPU DPM level '{}'", level)
                };
                let eff = self.modify_config(&desc, |cfg| {
                    cfg.igpu_dpm_level = next_val.clone();
                    Ok(())
                });
                if eff == GuiEffect::SavedConfig && !already_set {
                    self.snap.igpu.dpm_level = level.to_string();
                }
                eff
            }
            UiAction::ResetIgpuDpm => self.modify_config(
                "iGPU DPM level unset (stops managing; current value stays active until reboot)",
                |cfg| {
                    cfg.igpu_dpm_level = None;
                    Ok(())
                },
            ),
            UiAction::CoreSlider(_)
            | UiAction::AllCoresSlider
            | UiAction::TctlSlider
            | UiAction::PptSlider
            | UiAction::TdcSlider
            | UiAction::EdcSlider
            | UiAction::GfxCoSlider
            | UiAction::TdcSocSlider
            | UiAction::EdcSocSlider
            | UiAction::ProchotRampSlider
            | UiAction::PstateMinFreqSlider
            | UiAction::PstateMaxFreqSlider => GuiEffect::None,
            UiAction::ReloadLive => {
                self.dirty = DirtyFields::default();
                self.has_staged_edits = false;
                self.sticky_local_error = None;
                self.pending_force_reset = false;
                self.last_save_at = None;
                let disk_mtime = file_mtime_ms(&self.config_path);
                if disk_mtime > 0 {
                    self.last_saved_mtime_ms = disk_mtime;
                }
                let cfg = self.snap.config.clone();
                self.sync_staged_from_config(&cfg);
                self.status_banner =
                    "Reloaded saved configuration and discarded staged edits".to_string();
                self.status_is_err = false;
                GuiEffect::RefreshNow
            }
            UiAction::ApplyAndSave => self.commit_staged(),
            UiAction::Preset(preset_id) => {
                if preset_id == "cppc_tiered" && !self.per_core_co_supported() {
                    self.set_all_core_only_notice();
                    return GuiEffect::None;
                }
                // Allow replacing a damaged/unparseable config via 'stock' after a confirm click (#17).
                if preset_id == "stock" && self.pending_force_reset {
                    let detected_cpu = self.detected_cpu_model();
                    return match CpuAdjustConfig::overwrite_file_forced(
                        &self.config_path,
                        |cfg| {
                            cfg.cpu_model = detected_cpu.clone();
                            Ok(())
                        },
                    ) {
                        Ok(default_cfg) => {
                            let mtime = file_mtime_ms(&self.config_path);
                            self.pre_save_daemon_mtime_ms = self.snap.config_mtime_ms;
                            self.last_save_at = Some(Instant::now());
                            self.last_saved_mtime_ms = mtime;
                            self.snap.config = default_cfg.clone();
                            self.snap.config_mtime_ms = mtime;
                            self.dirty = DirtyFields::default();
                            self.has_staged_edits = false;
                            self.pending_force_reset = false;
                            self.sticky_local_error = None;
                            self.sync_staged_from_config(&default_cfg);
                            self.status_banner = format!(
                                "Replaced damaged config at {} with stock defaults",
                                self.config_path.display()
                            );
                            self.status_is_err = false;
                            GuiEffect::SavedConfig
                        }
                        Err(e) => {
                            let hint = if e.contains("Permission denied")
                                || e.contains("os error 13")
                                || e.contains("cpu-adjust")
                                || e.contains("Log out and back in")
                            {
                                if e.contains("Permission denied writing")
                                    || e.contains("You're in the 'cpu-adjust' group")
                                    || e.contains("Log out and back in")
                                {
                                    e
                                } else {
                                    config_permission_hint(&self.config_path)
                                }
                            } else {
                                format!("Failed to replace damaged config: {}", e)
                            };
                            self.status_banner = gui_permission_banner_from_hint(&hint);
                            self.sticky_local_error = Some(self.status_banner.clone());
                            self.status_is_err = true;
                            GuiEffect::None
                        }
                    };
                }

                let cpu_dir = self.cpu_dir.clone();
                let num_cores = self
                    .snap
                    .cores
                    .len()
                    .max(self.staged_offsets.len())
                    .max(1);
                let dirty = self.dirty.clone();
                let staged_all_co = self.staged_all_co;
                let staged_offsets = self.staged_offsets.clone();
                let tctl = self.staged_tctl_max;
                let ppt = self.staged_ppt;
                let tdc = self.staged_tdc;
                let edc = self.staged_edc;
                let gfx = self.staged_gfx_co;
                let scalar = self.staged_pbo_scalar;
                let tdc_soc = self.staged_tdc_soc;
                let edc_soc = self.staged_edc_soc;
                let ramp = self.staged_prochot_ramp;
                let min_f = self.staged_min_freq_mhz;
                let max_f = self.staged_max_freq_mhz;

                let preset_desc = if preset_id == "stock"
                    && (!self.snap.boot_baseline_co_available
                        || !self.snap.boot_baseline_limits_available)
                {
                    "preset 'stock' (stops managing; current value stays active until reboot)"
                        .to_string()
                } else {
                    format!("preset '{}'", preset_id)
                };
                let eff = self.modify_config(&preset_desc, |cfg| {
                    // Merge any staged edits from other tabs before applying the preset (#31).
                    Self::apply_dirty_fields_to_config(
                        cfg,
                        &dirty,
                        staged_all_co,
                        &staged_offsets,
                        tctl,
                        ppt,
                        tdc,
                        edc,
                        gfx,
                        scalar,
                        tdc_soc,
                        edc_soc,
                        ramp,
                        min_f,
                        max_f,
                    );
                    if cpu_dir.exists() {
                        cfg.apply_preset_from_sysfs(preset_id, &cpu_dir)?;
                        validate_config_topology(cfg, &cpu_dir)?;
                    } else {
                        cfg.apply_preset_for_cores(preset_id, num_cores)?;
                    }
                    Ok(())
                });
                if eff == GuiEffect::SavedConfig {
                    self.dirty = DirtyFields::default();
                    self.has_staged_edits = false;
                    let cfg = self.snap.config.clone();
                    self.sync_staged_from_config(&cfg);
                }
                eff
            }
            UiAction::ZoomIn => {
                self.font_zoom = (self.font_zoom + 0.1).clamp(0.75, 1.65);
                if self.sticky_local_error.is_none() {
                    self.status_banner = format!(
                        "Text scale set to {}%",
                        (self.font_zoom * 100.0).round() as i32
                    );
                    self.status_is_err = false;
                }
                GuiEffect::None
            }
            UiAction::ZoomOut => {
                self.font_zoom = (self.font_zoom - 0.1).clamp(0.75, 1.65);
                if self.sticky_local_error.is_none() {
                    self.status_banner = format!(
                        "Text scale set to {}%",
                        (self.font_zoom * 100.0).round() as i32
                    );
                    self.status_is_err = false;
                }
                GuiEffect::None
            }
            UiAction::ZoomReset => {
                self.font_zoom = 1.0;
                if self.sticky_local_error.is_none() {
                    self.status_banner = "Text scale reset to 100%".to_string();
                    self.status_is_err = false;
                }
                GuiEffect::None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_dirty_fields_to_config(
        cfg: &mut CpuAdjustConfig,
        dirty: &DirtyFields,
        staged_all_co: i16,
        staged_offsets: &[Option<i16>],
        tctl: Option<u32>,
        ppt: Option<u32>,
        tdc: Option<u32>,
        edc: Option<u32>,
        gfx: Option<i16>,
        scalar: Option<u32>,
        tdc_soc: Option<u32>,
        edc_soc: Option<u32>,
        ramp: Option<u32>,
        min_f: Option<u32>,
        max_f: Option<u32>,
    ) {
        if dirty.core_offsets {
            cfg.apply_staged_co_edits(
                dirty.co_reset_to_bios,
                if dirty.all_co_dirty {
                    Some(staged_all_co)
                } else {
                    None
                },
                &dirty.dirty_cores,
                staged_offsets,
            );
        }
        if dirty.tctl_max {
            cfg.tctl_max_c = tctl;
        }
        if dirty.ppt {
            cfg.ppt_limit_w = ppt;
        }
        if dirty.tdc {
            cfg.tdc_limit_a = tdc;
        }
        if dirty.edc {
            cfg.edc_limit_a = edc;
        }
        if dirty.gfx_co {
            cfg.gfx_co_margin = gfx;
        }
        if dirty.pbo_scalar {
            cfg.pbo_scalar = scalar;
        }
        if dirty.tdc_soc {
            cfg.tdc_soc_limit_a = tdc_soc;
        }
        if dirty.edc_soc {
            cfg.edc_soc_limit_a = edc_soc;
        }
        if dirty.prochot_ramp {
            cfg.prochot_ramp_ms = ramp;
        }
        if dirty.min_freq {
            cfg.scaling_min_freq_mhz = min_f;
        }
        if dirty.max_freq {
            cfg.scaling_max_freq_mhz = max_f;
        }
    }

    pub fn commit_staged(&mut self) -> GuiEffect {
        let dirty = self.dirty.clone();
        let staged_all_co = self.staged_all_co;
        let offsets = self.staged_offsets.clone();
        let tctl = self.staged_tctl_max;
        let ppt = self.staged_ppt;
        let tdc = self.staged_tdc;
        let edc = self.staged_edc;
        let gfx = self.staged_gfx_co;
        let scalar = self.staged_pbo_scalar;
        let tdc_soc = self.staged_tdc_soc;
        let edc_soc = self.staged_edc_soc;
        let ramp = self.staged_prochot_ramp;
        let min_f = self.staged_min_freq_mhz;
        let max_f = self.staged_max_freq_mhz;
        let cpu_dir = self.cpu_dir.clone();

        let eff = self.modify_config("staged configuration changes", |cfg| {
            Self::apply_dirty_fields_to_config(
                cfg,
                &dirty,
                staged_all_co,
                &offsets,
                tctl,
                ppt,
                tdc,
                edc,
                gfx,
                scalar,
                tdc_soc,
                edc_soc,
                ramp,
                min_f,
                max_f,
            );
            if cpu_dir.exists() {
                validate_config_topology(cfg, &cpu_dir)?;
            }
            Ok(())
        });

        if eff == GuiEffect::SavedConfig {
            self.dirty = DirtyFields::default();
            self.has_staged_edits = false;
            let cfg = self.snap.config.clone();
            self.sync_staged_from_config(&cfg);
        }
        eff
    }

    pub fn handle_scroll(&mut self, mx: i32, my: i32, delta: i32) -> bool {
        let mut hit = None;
        for reg in &self.regions {
            if mx >= reg.x && mx <= reg.x + reg.w && my >= reg.y && my <= reg.y + reg.h {
                hit = Some(*reg);
                break;
            }
        }
        let Some(reg) = hit else {
            return false;
        };
        match reg.action {
            UiAction::CoreSlider(idx) | UiAction::StepCore(idx, _) | UiAction::ToggleCoreCo(idx) => {
                if !self.per_core_co_supported() {
                    self.set_all_core_only_notice();
                    return false;
                }
                let Some(Some(cur)) = self.staged_offsets.get(idx).copied() else {
                    return false;
                };
                self.staged_offsets[idx] = Some((cur + delta as i16).clamp(-50, 10));
                self.dirty.dirty_cores.insert(idx);
                self.staged_co_set = true;
                self.dirty.core_offsets = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::AllCoresSlider | UiAction::StepAllCores(_) => {
                if !self.staged_co_set {
                    return false;
                }
                let next = (self.staged_all_co + delta as i16).clamp(-50, 10);
                self.staged_all_co = next;
                self.staged_offsets.fill(Some(next));
                self.dirty.all_co_dirty = true;
                self.dirty.dirty_cores.clear();
                self.dirty.co_reset_to_bios = false;
                self.dirty.core_offsets = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::TctlSlider | UiAction::StepTctlMax(_) => {
                let Some(cur) = self.staged_tctl_max else {
                    return false;
                };
                self.staged_tctl_max = Some((cur as i32 + delta).clamp(45, 95) as u32);
                self.dirty.tctl_max = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::PptSlider => {
                let Some(cur) = self.staged_ppt else {
                    return false;
                };
                self.staged_ppt = Some((cur as i32 + delta).clamp(35, 230) as u32);
                self.dirty.ppt = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::TdcSlider => {
                let Some(cur) = self.staged_tdc else {
                    return false;
                };
                self.staged_tdc = Some((cur as i32 + delta).clamp(20, 180) as u32);
                self.dirty.tdc = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::EdcSlider => {
                let Some(cur) = self.staged_edc else {
                    return false;
                };
                self.staged_edc = Some((cur as i32 + delta).clamp(30, 250) as u32);
                self.dirty.edc = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::GfxCoSlider | UiAction::StepGfxCo(_) => {
                let Some(cur) = self.staged_gfx_co else {
                    return false;
                };
                self.staged_gfx_co = Some((cur + delta as i16).clamp(-30, 10));
                self.dirty.gfx_co = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::TdcSocSlider => {
                let Some(cur) = self.staged_tdc_soc else {
                    return false;
                };
                self.staged_tdc_soc = Some((cur as i32 + delta).clamp(10, 80) as u32);
                self.dirty.tdc_soc = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::EdcSocSlider => {
                let Some(cur) = self.staged_edc_soc else {
                    return false;
                };
                self.staged_edc_soc = Some((cur as i32 + delta).clamp(15, 120) as u32);
                self.dirty.edc_soc = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::ProchotRampSlider => {
                let Some(cur) = self.staged_prochot_ramp else {
                    return false;
                };
                self.staged_prochot_ramp = Some((cur as i32 + delta).clamp(1, 100) as u32);
                self.dirty.prochot_ramp = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::PstateMinFreqSlider => {
                let Some(cur) = self.staged_min_freq_mhz else {
                    return false;
                };
                let hw_min = self.snap.pstate.cpuinfo_min_freq_mhz.max(400) as i32;
                let hw_max = if self.snap.pstate.cpuinfo_max_freq_mhz > 0 {
                    self.snap.pstate.cpuinfo_max_freq_mhz.max(hw_min as u32) as i32
                } else {
                    5500i32.max(hw_min)
                };
                let max_cap = self.staged_max_freq_mhz.unwrap_or(hw_max as u32) as i32;
                self.staged_min_freq_mhz =
                    Some(safe_clamp_i32(cur as i32 + delta * 50, hw_min, max_cap) as u32);
                self.dirty.min_freq = true;
                self.has_staged_edits = true;
                true
            }
            UiAction::PstateMaxFreqSlider => {
                let Some(cur) = self.staged_max_freq_mhz else {
                    return false;
                };
                let hw_min = self.snap.pstate.cpuinfo_min_freq_mhz.max(400) as i32;
                let hw_max = if self.snap.pstate.cpuinfo_max_freq_mhz > 0 {
                    self.snap.pstate.cpuinfo_max_freq_mhz.max(hw_min as u32) as i32
                } else {
                    5500i32.max(hw_min)
                };
                let min_floor = self.staged_min_freq_mhz.unwrap_or(hw_min as u32) as i32;
                self.staged_max_freq_mhz =
                    Some(safe_clamp_i32(cur as i32 + delta * 50, min_floor, hw_max) as u32);
                self.dirty.max_freq = true;
                self.has_staged_edits = true;
                true
            }
            _ => false,
        }
    }
}
