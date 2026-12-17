pub mod board_sensors;
pub mod igpu;
pub mod pm_table;
pub mod pstate;
pub mod topology;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use crate::config::CpuAdjustConfig;

pub use board_sensors::{read_board_telemetry_from, BoardTelemetry, DEFAULT_HWMON_SYSFS_ROOT};
pub use igpu::{
    read_igpu_telemetry_from, set_igpu_dpm_level_at, IgpuTelemetry, DEFAULT_DRM_SYSFS_ROOT,
};
pub use pm_table::{
    parse_pm_table_bytes, PmTableTelemetry, SmuAdvancedTelemetry, PM_TABLE_VERSION_RAPHAEL,
};
#[cfg_attr(not(test), allow(unused_imports))]
pub use pm_table::{PM_TABLE_VERSION_GRANITE_RIDGE_1CCD, PM_TABLE_VERSION_GRANITE_RIDGE_2CCD};
pub use pstate::{
    read_amd_pstate_telemetry_from, set_amd_pstate_boost_at, set_amd_pstate_dynamic_epp_at,
    set_amd_pstate_epp_at, set_amd_pstate_freq_limits_mhz_at, set_amd_pstate_governor_at,
    AmdPstateTelemetry,
};
pub use topology::{
    cppc_tier_info, detect_board_name_from, detect_cpu_model_name_from, detect_num_cores,
    detect_num_cores_from, is_effective_root, read_core_topologies_from, validate_config_topology,
    validate_per_core_co_topology_from, DEFAULT_CPU_SYSFS_ROOT, DEFAULT_DMI_SYSFS_DIR,
    DEFAULT_PROC_CPUINFO_PATH,
};

pub const SYSFS_SMU_DIR: &str = "/sys/kernel/ryzen_smu_drv";
pub const DEFAULT_DAEMON_LOCK_PATH: &str = "/run/cpu-adjust/daemon.lock";
pub const DEFAULT_BOOT_BASELINE_PATH: &str = "/run/cpu-adjust/boot_baseline";
pub const DEFAULT_HW_TOUCHED_PATH: &str = "/run/cpu-adjust/hw_touched";
pub const EXPECTED_DRV_VERSION: &str = "0.1.7";
pub const CODENAME_RAPHAEL: u32 = 20;
pub const CODENAME_GRANITERIDGE: u32 = 23;
pub const ZEN4_CPU_FAMILY: u32 = 25;
pub const ZEN5_CPU_FAMILY: u32 = 26;
pub const MAX_RYZEN_CORES: usize = 16;
pub const DEFAULT_TCTL_MAX_C: u32 = 95;

/// Returns a human-readable AMD codename label for the `ryzen_smu` numeric `codename` ID.
pub fn codename_display_name(codename: u32) -> &'static str {
    match codename {
        4 => "Matisse",
        12 => "Vermeer",
        20 => "Raphael",
        21 => "Phoenix",
        22 => "Strix Point",
        23 => "Granite Ridge",
        24 => "Hawk Point",
        _ => "Unknown",
    }
}

static SMU_CMD_MUTEX: Mutex<()> = Mutex::new(());

extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
    fn fchmod(fd: i32, mode: u32) -> i32;
}
const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const LOCK_UN: i32 = 8;

/// Identifies who currently holds `/run/cpu-adjust/daemon.lock` (Round 5 Fix 3, finding #3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockHolderKind {
    Daemon(String),
    DirectApply(String),
    Unknown,
}

/// Outcome of attempting to acquire `/run/cpu-adjust/daemon.lock` for a short root direct-apply.
#[derive(Debug)]
pub enum DirectApplyLockOutcome {
    Acquired(DaemonLockGuard),
    DaemonRunning,
    BusyDirectApply(String),
    Unprivileged,
}

/// Exclusive flock guard on `/run/cpu-adjust/daemon.lock` (mode 0600, root).
/// Held by the daemon for its entire lifetime (with `"daemon <pid>\n"` written inside),
/// and briefly by root CLI/TUI/GUI during direct hardware apply when no daemon is running
/// (with `"direct-apply <pid>\n"` written inside).
#[derive(Debug)]
pub struct DaemonLockGuard {
    file: fs::File,
    lock_path: PathBuf,
    dev: u64,
    ino: u64,
}

impl DaemonLockGuard {
    /// Verifies that the locked file descriptor still refers to the same `(st_dev, st_ino)` at `lock_path` (#1, #12).
    pub fn verify_still_linked(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        match fs::symlink_metadata(&self.lock_path) {
            Ok(meta) => meta.dev() == self.dev && meta.ino() == self.ino,
            Err(_) => false,
        }
    }
}

impl Drop for DaemonLockGuard {
    fn drop(&mut self) {
        let _ = self.file.set_len(0);
        let _ = self.file.seek(SeekFrom::Start(0));
        unsafe {
            let _ = flock(self.file.as_raw_fd(), LOCK_UN);
        }
    }
}

/// Once-per-boot hardware baseline captured to `/run/cpu-adjust/boot_baseline` before the first apply
/// (Round 5 Fix 1, finding #1).
/// Because `/run/cpu-adjust` is tmpfs with `RuntimeDirectoryPreserve=yes`, this file persists across
/// daemon restarts within the same boot and is cleared automatically on reboot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootBaseline {
    pub core_margins: Option<Vec<i16>>,
    pub tctl_limit_c: Option<u32>,
    pub ppt_limit_w: Option<u32>,
    pub tdc_limit_a: Option<u32>,
    pub edc_limit_a: Option<u32>,
}

fn write_runtime_file_atomic(path: &Path, payload: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    if let Some(parent) = path.parent() {
        if !parent.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| {
                    format!(
                        "Failed to create runtime directory {}: {}",
                        parent.display(),
                        e
                    )
                })?;
        }
    }

    let tmp_path = PathBuf::from(format!("{}.tmp.{}", path.display(), std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let mut tmp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(crate::config::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp_path)
        .map_err(|e| format!("Failed to create {}: {}", tmp_path.display(), e))?;
    if let Err(e) = tmp_file
        .write_all(payload)
        .and_then(|_| tmp_file.sync_all())
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to write {}: {}", tmp_path.display(), e));
    }
    drop(tmp_file);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to rename {} to {}: {}",
            tmp_path.display(),
            path.display(),
            e
        ));
    }
    if let Some(parent) = path.parent() {
        if let Ok(dir_f) = fs::File::open(parent) {
            let _ = dir_f.sync_all();
        }
    }
    Ok(())
}

impl BootBaseline {
    pub fn has_co_baseline(&self) -> bool {
        self.core_margins.as_ref().is_some_and(|m| !m.is_empty())
    }

    pub fn has_limits_baseline(&self) -> bool {
        self.tctl_limit_c.is_some()
            || self.ppt_limit_w.is_some()
            || self.tdc_limit_a.is_some()
            || self.edc_limit_a.is_some()
    }

    pub fn has_any_baseline(&self) -> bool {
        self.has_co_baseline() || self.has_limits_baseline()
    }

    /// Loads and strictly validates a `BootBaseline` file from `path`.
    /// Any missing `version=1` header, non-regular file, unknown key, or out-of-range value is
    /// treated as a corrupt file and returns `None` ("no baseline").
    /// A valid `version=1` file where all fields are `none` represents a persisted failed capture
    /// attempt (Round 6 Fix 1) and returns `None` quietly so restarts never re-capture.
    pub fn load_from_path(path: &Path) -> Option<Self> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let file = OpenOptions::new()
            .read(true)
            .custom_flags(crate::config::O_NOFOLLOW | crate::config::O_NONBLOCK)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.file_type().is_file()
            || (meta.mode() & crate::config::S_IFMT) != crate::config::S_IFREG
            || meta.len() == 0
            || meta.len() > 4096
        {
            eprintln!(
                "[cpu-adjust] Ignoring corrupt or non-regular boot baseline {}",
                path.display()
            );
            return None;
        }

        let mut text = String::new();
        file.take(4096).read_to_string(&mut text).ok()?;

        let mut saw_version = false;
        let mut saw_any_field = false;
        let mut base = BootBaseline::default();

        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                eprintln!(
                    "[cpu-adjust] Ignoring corrupt boot baseline {} (malformed line)",
                    path.display()
                );
                return None;
            };
            let key = k.trim();
            let val = v.trim();
            match key {
                "version" => {
                    if val != "1" {
                        eprintln!(
                            "[cpu-adjust] Ignoring boot baseline {} with unsupported version",
                            path.display()
                        );
                        return None;
                    }
                    saw_version = true;
                }
                "core_margins" => {
                    saw_any_field = true;
                    if val == "none" {
                        base.core_margins = None;
                    } else {
                        let mut margins = Vec::new();
                        for part in val.split(',') {
                            let parsed: i16 = part.trim().parse().ok()?;
                            if !(-50..=10).contains(&parsed) {
                                eprintln!(
                                    "[cpu-adjust] Ignoring corrupt boot baseline {} (core_margins out of range)",
                                    path.display()
                                );
                                return None;
                            }
                            margins.push(parsed);
                        }
                        if margins.is_empty() || margins.len() > MAX_RYZEN_CORES {
                            return None;
                        }
                        base.core_margins = Some(margins);
                    }
                }
                "tctl_limit_c" => {
                    saw_any_field = true;
                    if val == "none" {
                        base.tctl_limit_c = None;
                    } else {
                        let parsed: u32 = val.parse().ok()?;
                        if !(45..=95).contains(&parsed) {
                            return None;
                        }
                        base.tctl_limit_c = Some(parsed);
                    }
                }
                "ppt_limit_w" => {
                    saw_any_field = true;
                    if val == "none" {
                        base.ppt_limit_w = None;
                    } else {
                        let parsed: u32 = val.parse().ok()?;
                        if !(35..=230).contains(&parsed) {
                            return None;
                        }
                        base.ppt_limit_w = Some(parsed);
                    }
                }
                "tdc_limit_a" => {
                    saw_any_field = true;
                    if val == "none" {
                        base.tdc_limit_a = None;
                    } else {
                        let parsed: u32 = val.parse().ok()?;
                        if !(20..=180).contains(&parsed) {
                            return None;
                        }
                        base.tdc_limit_a = Some(parsed);
                    }
                }
                "edc_limit_a" => {
                    saw_any_field = true;
                    if val == "none" {
                        base.edc_limit_a = None;
                    } else {
                        let parsed: u32 = val.parse().ok()?;
                        if !(30..=250).contains(&parsed) {
                            return None;
                        }
                        base.edc_limit_a = Some(parsed);
                    }
                }
                _ => {
                    eprintln!(
                        "[cpu-adjust] Ignoring corrupt boot baseline {} (unknown key)",
                        path.display()
                    );
                    return None;
                }
            }
        }

        if !saw_version || !saw_any_field {
            eprintln!(
                "[cpu-adjust] Ignoring incomplete boot baseline {}",
                path.display()
            );
            return None;
        }
        if !base.has_any_baseline() {
            return None;
        }
        Some(base)
    }

    pub fn serialize(&self) -> String {
        let mut out = String::from("version=1\n");
        match self.core_margins {
            Some(ref m) if !m.is_empty() => {
                let joined: Vec<String> = m.iter().map(|v| v.to_string()).collect();
                out.push_str(&format!("core_margins={}\n", joined.join(",")));
            }
            _ => out.push_str("core_margins=none\n"),
        }
        match self.tctl_limit_c {
            Some(v) => out.push_str(&format!("tctl_limit_c={}\n", v)),
            None => out.push_str("tctl_limit_c=none\n"),
        }
        match self.ppt_limit_w {
            Some(v) => out.push_str(&format!("ppt_limit_w={}\n", v)),
            None => out.push_str("ppt_limit_w=none\n"),
        }
        match self.tdc_limit_a {
            Some(v) => out.push_str(&format!("tdc_limit_a={}\n", v)),
            None => out.push_str("tdc_limit_a=none\n"),
        }
        match self.edc_limit_a {
            Some(v) => out.push_str(&format!("edc_limit_a={}\n", v)),
            None => out.push_str("edc_limit_a=none\n"),
        }
        out
    }

    /// Writes `self` atomically to `path` (`mode 0600`).
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let payload = self.serialize();
        write_runtime_file_atomic(path, payload.as_bytes())
    }

    /// Writes the `/run/cpu-adjust/hw_touched` marker (`mode 0600`) indicating this tool
    /// has attempted or performed hardware SMU/limit writes during the current boot.
    pub fn write_hw_touched(path: &Path) -> Result<(), String> {
        write_runtime_file_atomic(path, b"touched=1\n")
    }

    /// Reads the untouched boot CO margins and PM-table limits from `smu` before the first apply
    /// and writes the result atomically to `smu.boot_baseline_path`.
    /// Even if every read fails, persists the `version=1` all-`none` "capture attempted" file so
    /// a subsequent restart never re-captures already-modified values (Round 6 Fix 1).
    pub fn capture_and_save(smu: &RyzenSmu) -> Option<Self> {
        if !smu.is_driver_loaded() || !smu.has_smu_privilege() {
            return None;
        }
        let baseline = match smu.verify() {
            Ok(verified) => {
                let core_margins = verified
                    .get_all_core_co_margins()
                    .or_else(|_| verified.get_all_core_co_margins())
                    .ok();
                let pm = verified.read_pm_table().ok();
                BootBaseline {
                    core_margins,
                    tctl_limit_c: pm
                        .as_ref()
                        .map(|p| p.tctl_limit_c.round() as u32)
                        .filter(|&v| (45..=95).contains(&v)),
                    ppt_limit_w: pm
                        .as_ref()
                        .map(|p| p.ppt_limit_w.round() as u32)
                        .filter(|&v| (35..=230).contains(&v)),
                    tdc_limit_a: pm
                        .as_ref()
                        .map(|p| p.tdc_limit_a.round() as u32)
                        .filter(|&v| (20..=180).contains(&v)),
                    edc_limit_a: pm
                        .as_ref()
                        .map(|p| p.edc_limit_a.round() as u32)
                        .filter(|&v| (30..=250).contains(&v)),
                }
            }
            Err(_) => BootBaseline::default(),
        };
        if let Err(e) = baseline.save_atomic(&smu.boot_baseline_path) {
            eprintln!("[cpu-adjust] Warning: {}", e);
        }
        if baseline.has_any_baseline() {
            Some(baseline)
        } else {
            None
        }
    }

    /// Loads an existing boot baseline from `smu.boot_baseline_path` without capturing.
    pub fn load_existing(smu: &RyzenSmu) -> Option<Self> {
        if !smu.boot_baseline_path.exists() {
            return None;
        }
        Self::load_from_path(&smu.boot_baseline_path)
    }

    /// Shared pre-write baseline guard called by every applier (daemon and root direct-apply)
    /// before its first SMU/limit write of the boot (Round 6 Fix 1):
    /// - If `boot_baseline_path` already exists, loads and validates it (and ensures `hw_touched` exists).
    /// - Else if `hw_touched_path` already exists, treats the baseline as *unavailable* (`None`) and never captures.
    /// - Else captures the baseline first (persisting even a failed attempt) and then creates `hw_touched_path`.
    pub fn ensure_before_smu_write(smu: &RyzenSmu) -> Option<Self> {
        if smu.boot_baseline_path.exists() {
            let loaded = Self::load_from_path(&smu.boot_baseline_path);
            if !smu.hw_touched_path.exists() && smu.has_smu_privilege() {
                let _ = Self::write_hw_touched(&smu.hw_touched_path);
            }
            return loaded;
        }
        if smu.hw_touched_path.exists() {
            return None;
        }
        if smu.is_driver_loaded() && smu.has_smu_privilege() {
            let captured = Self::capture_and_save(smu);
            let _ = Self::write_hw_touched(&smu.hw_touched_path);
            return captured;
        }
        None
    }

    /// Companion file in `/run/cpu-adjust/` recording the last `CpuAdjustConfig` applied by the daemon
    /// or root direct-apply during this boot, so both paths share one view of what is currently applied.
    pub fn last_applied_path(boot_baseline_path: &Path) -> PathBuf {
        PathBuf::from(format!(
            "{}.last_applied.toml",
            boot_baseline_path.display()
        ))
    }

    pub fn load_last_applied(smu: &RyzenSmu) -> Option<CpuAdjustConfig> {
        let p = Self::last_applied_path(&smu.boot_baseline_path);
        if !p.exists() {
            return None;
        }
        CpuAdjustConfig::load_from_path(&p).ok()
    }

    pub fn save_last_applied(smu: &RyzenSmu, cfg: &CpuAdjustConfig) {
        let p = Self::last_applied_path(&smu.boot_baseline_path);
        let serialized = cfg.to_toml_string();
        let _ = write_runtime_file_atomic(&p, serialized.as_bytes());
    }
}

/// Trait representing a discoverable AMD hardware subsystem with active/inactive detection
/// and step-by-step enablement instructions when inactive or not installed.
pub trait HardwareSubsystem {
    fn subsystem_name(&self) -> &'static str;
    fn driver_or_module_name(&self) -> &'static str;
    fn sysfs_interface_path(&self) -> &'static str;
    fn is_active(&self) -> bool;
    fn setup_guide_steps(&self) -> &'static [(&'static str, &'static str)];
}

/// SMU return status codes from `ryzen_smu`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmuStatus {
    Ok,
    Failed,
    UnknownCmd,
    RejectedPrereq,
    RejectedBusy,
    CommandTimeout,
    InvalidArgument,
    Unsupported,
    Other(u32),
}

impl SmuStatus {
    pub fn from_raw(val: u32) -> Self {
        match val {
            0x01 => Self::Ok,
            0xFF => Self::Failed,
            0xFE => Self::UnknownCmd,
            0xFD => Self::RejectedPrereq,
            0xFC => Self::RejectedBusy,
            0xFB => Self::CommandTimeout,
            0xFA => Self::InvalidArgument,
            0xF9 => Self::Unsupported,
            other => Self::Other(other),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Ok => "OK (0x01)",
            Self::Failed => "Failed (0xFF)",
            Self::UnknownCmd => "Unknown Command (0xFE)",
            Self::RejectedPrereq => "Rejected - Prerequisite Unmet (0xFD)",
            Self::RejectedBusy => "Rejected - Busy (0xFC)",
            Self::CommandTimeout => "Command Timed Out (0xFB)",
            Self::InvalidArgument => "Invalid Argument (0xFA)",
            Self::Unsupported => "Unsupported Platform/Feature (0xF9)",
            Self::Other(_) => "Unrecognized SMU Status",
        }
    }
}

/// Target SMU mailbox
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mailbox {
    Rsmu,
    Mp1,
}

impl Mailbox {
    pub fn cmd_filename(&self) -> &'static str {
        match self {
            Self::Rsmu => "rsmu_cmd",
            Self::Mp1 => "mp1_smu_cmd",
        }
    }
}

/// Raphael (Zen 4 / Ryzen 7000) SMU Command IDs
pub mod cmd {
    // RSMU Mailbox (0x03B10524)
    pub const RSMU_SET_DLDO_PSM_MARGIN: u32 = 0x06;
    pub const RSMU_SET_ALL_DLDO_PSM_MARGIN: u32 = 0x07;
    pub const RSMU_SET_GFX_DLDO_PSM_MARGIN: u32 = 0x08;
    pub const RSMU_GET_DLDO_PSM_MARGIN: u32 = 0xD5;
    pub const RSMU_GET_GFX_DLDO_PSM_MARGIN: u32 = 0xD6;
    pub const RSMU_SET_PPT_FAST_LIMIT: u32 = 0x56;
    pub const RSMU_SET_TDC_VDD_LIMIT: u32 = 0x57;
    pub const RSMU_SET_EDC_VDD_LIMIT: u32 = 0x58;
    pub const RSMU_SET_TCTL_MAX: u32 = 0x59;
    pub const RSMU_SET_PROCHOT_DEASSERTION_RAMP: u32 = 0x5A;
    pub const RSMU_SET_FIT_LIMIT_SCALAR: u32 = 0x5E;
    pub const RSMU_SET_TDC_SOC_LIMIT: u32 = 0x6B;
    pub const RSMU_SET_EDC_SOC_LIMIT: u32 = 0x6C;
    pub const RSMU_GET_FIT_LIMIT_SCALAR: u32 = 0x6D;

    // MP1 Mailbox (0x03B10530)
    pub const MP1_SET_DLDO_PSM_MARGIN: u32 = 0x35;
    pub const MP1_SET_ALL_DLDO_PSM_MARGIN: u32 = 0x36;
    pub const MP1_SET_TDC_VDD_LIMIT: u32 = 0x3C;
    pub const MP1_SET_EDC_VDD_LIMIT: u32 = 0x3D;
    pub const MP1_SET_PPT_FAST_LIMIT: u32 = 0x3E;
    pub const MP1_SET_TCTL_MAX: u32 = 0x3F;
}

/// Information about the loaded SMU driver and CPU
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmuInfo {
    pub drv_version: String,
    pub smu_version: String,
    pub codename: u32,
    pub mp1_if_version: u32,
}

/// Encodes the 32-bit SMU argument for per-core Curve Optimizer (`SetDldoPsmMargin` / `GetDldoPsmMargin`).
///
/// Bit layout on Zen 3 / Zen 4 (Raphael):
/// - `[31:28]` CCD index (`0` on single-CCD Ryzen 7 7700X, `0..1` on dual-CCD)
/// - `[27:24]` CCX index (`0` on Zen 4)
/// - `[23:20]` Core index within CCX (`0..7`)
/// - `[19:16]` Reserved (`0`)
/// - `[15:0]`  Signed 16-bit Curve Optimizer margin (two's complement, e.g. `-10` -> `0xFFF6`)
pub fn encode_core_margin_arg(ccd: u8, ccx: u8, core: u8, margin: i16) -> u32 {
    let mask =
        (((ccd as u32) & 0xF) << 28) | (((ccx as u32) & 0xF) << 24) | (((core as u32) & 0xF) << 20);
    let margin_bits = (margin as u16) as u32;
    mask | margin_bits
}

/// Decodes `(ccd, core_in_ccd)` from an encoded per-core margin argument.
pub fn decode_core_margin_target(raw_arg0: u32) -> (u8, u8) {
    let ccd = ((raw_arg0 >> 28) & 0xF) as u8;
    let core = ((raw_arg0 >> 20) & 0xF) as u8;
    (ccd, core)
}

/// Decodes the signed 16-bit Curve Optimizer margin from `arg0` returned by `GetDldoPsmMargin` (`0xD5`).
pub fn decode_core_margin(raw_arg0: u32) -> i16 {
    (raw_arg0 & 0xFFFF) as u16 as i16
}

/// Encodes an all-core Curve Optimizer margin (`SetAllDldoPsmMargin`).
pub fn encode_all_core_margin_arg(margin: i16) -> u32 {
    (margin as u16) as u32
}

/// In-memory simulated SMU mailbox used only when `RyzenSmu::with_sysfs_root` is constructed for tests.
#[derive(Debug, Default)]
pub struct MockSmuMailbox {
    pub commands: Vec<(Mailbox, u32, [u32; 6])>,
    pub core_margins: BTreeMap<(u8, u8), i16>,
    pub gfx_margin: i16,
    pub pbo_scalar: u32,
    pub fail_ops: BTreeSet<u32>,
    pub fail_06_targets: BTreeSet<(u8, u8)>,
    pub fail_d5_targets: BTreeSet<(u8, u8)>,
    pub ppt_clamp_w: Option<u32>,
}

/// Client for interacting with `/sys/kernel/ryzen_smu_drv/` and related platform sysfs trees.
#[derive(Clone)]
pub struct RyzenSmu {
    pub base_dir: PathBuf,
    pub cpu_dir: PathBuf,
    pub drm_dir: PathBuf,
    pub hwmon_dir: PathBuf,
    pub cpuinfo_path: PathBuf,
    pub proc_dir: PathBuf,
    pub dmi_dir: PathBuf,
    pub daemon_lock_path: PathBuf,
    pub boot_baseline_path: PathBuf,
    pub hw_touched_path: PathBuf,
    mock_mailbox: Option<Arc<Mutex<MockSmuMailbox>>>,
}

impl Default for RyzenSmu {
    fn default() -> Self {
        Self::new()
    }
}

impl RyzenSmu {
    pub fn new() -> Self {
        Self {
            base_dir: PathBuf::from(SYSFS_SMU_DIR),
            cpu_dir: PathBuf::from(DEFAULT_CPU_SYSFS_ROOT),
            drm_dir: PathBuf::from(DEFAULT_DRM_SYSFS_ROOT),
            hwmon_dir: PathBuf::from(DEFAULT_HWMON_SYSFS_ROOT),
            cpuinfo_path: PathBuf::from(DEFAULT_PROC_CPUINFO_PATH),
            proc_dir: PathBuf::from("/proc"),
            dmi_dir: PathBuf::from(DEFAULT_DMI_SYSFS_DIR),
            daemon_lock_path: PathBuf::from(DEFAULT_DAEMON_LOCK_PATH),
            boot_baseline_path: PathBuf::from(DEFAULT_BOOT_BASELINE_PATH),
            hw_touched_path: PathBuf::from(DEFAULT_HW_TOUCHED_PATH),
            mock_mailbox: None,
        }
    }

    /// Creates a `RyzenSmu` rooted entirely under `sysfs_root` with an in-memory simulated mailbox.
    /// Used by unit/integration tests so tests never touch the host's `/sys` or `/proc`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_sysfs_root(sysfs_root: &Path) -> Self {
        Self {
            base_dir: sysfs_root.join("sys/kernel/ryzen_smu_drv"),
            cpu_dir: sysfs_root.join("sys/devices/system/cpu"),
            drm_dir: sysfs_root.join("sys/class/drm"),
            hwmon_dir: sysfs_root.join("sys/class/hwmon"),
            cpuinfo_path: sysfs_root.join("proc/cpuinfo"),
            proc_dir: sysfs_root.join("proc"),
            dmi_dir: sysfs_root.join("sys/devices/virtual/dmi/id"),
            daemon_lock_path: sysfs_root.join("run/cpu-adjust/daemon.lock"),
            boot_baseline_path: sysfs_root.join("run/cpu-adjust/boot_baseline"),
            hw_touched_path: sysfs_root.join("run/cpu-adjust/hw_touched"),
            mock_mailbox: Some(Arc::new(Mutex::new(MockSmuMailbox {
                pbo_scalar: 1,
                ..Default::default()
            }))),
        }
    }

    fn inspect_lock_holder(file: &mut fs::File) -> LockHolderKind {
        for pass in 0..2 {
            let _ = file.seek(SeekFrom::Start(0));
            let mut buf = [0u8; 128];
            let n = file.read(&mut buf).unwrap_or(0);
            let text = String::from_utf8_lossy(&buf[..n]);
            let trimmed = text.lines().next().unwrap_or("").trim();
            if trimmed.starts_with("daemon") {
                return LockHolderKind::Daemon(trimmed.to_string());
            }
            if trimmed.starts_with("direct-apply") {
                return LockHolderKind::DirectApply(trimmed.to_string());
            }
            if pass == 0 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        LockHolderKind::Unknown
    }

    /// Single non-blocking attempt to acquire `self.daemon_lock_path` and stamp `role` (`"daemon"` or `"direct-apply"`).
    /// Returns `Ok(DaemonLockGuard)` on success, `Err(Ok(LockHolderKind))` if another process currently holds `flock`,
    /// or `Err(Err(String))` on a filesystem/validation error.
    pub fn try_acquire_lock_with_role(
        &self,
        role: &str,
    ) -> Result<DaemonLockGuard, Result<LockHolderKind, String>> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

        for _attempt in 0..4 {
            if let Some(parent) = self.daemon_lock_path.parent() {
                if !parent.exists() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)
                        .map_err(|e| {
                            Err(format!(
                                "Failed to create daemon lock directory {}: {}",
                                parent.display(),
                                e
                            ))
                        })?;
                }
            }

            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .custom_flags(crate::config::O_NOFOLLOW | crate::config::O_NONBLOCK)
                .mode(0o600)
                .open(&self.daemon_lock_path)
                .map_err(|e| {
                    Err(format!(
                        "Failed to open daemon lock {}: {}",
                        self.daemon_lock_path.display(),
                        e
                    ))
                })?;

            let meta = file.metadata().map_err(|e| {
                Err(format!(
                    "Failed to fstat daemon lock {}: {}",
                    self.daemon_lock_path.display(),
                    e
                ))
            })?;
            if !meta.file_type().is_file()
                || (meta.mode() & crate::config::S_IFMT) != crate::config::S_IFREG
            {
                return Err(Err(format!(
                    "Refusing to lock {}: not a regular file",
                    self.daemon_lock_path.display()
                )));
            }
            unsafe {
                let _ = fchmod(file.as_raw_fd(), 0o600);
            }

            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            if rc != 0 {
                let holder = Self::inspect_lock_holder(&mut file);
                return Err(Ok(holder));
            }

            // Re-verify that the locked fd's (st_dev, st_ino) still matches the current path on disk (#1, #12).
            let fd_meta = file.metadata().map_err(|e| {
                Err(format!(
                    "Failed to fstat locked daemon lock {}: {}",
                    self.daemon_lock_path.display(),
                    e
                ))
            })?;
            if let Ok(path_meta) = fs::symlink_metadata(&self.daemon_lock_path) {
                if path_meta.file_type().is_file()
                    && path_meta.dev() == fd_meta.dev()
                    && path_meta.ino() == fd_meta.ino()
                {
                    let tag = format!("{} {}\n", role, std::process::id());
                    let _ = file.set_len(0);
                    let _ = file.seek(SeekFrom::Start(0));
                    let _ = file.write_all(tag.as_bytes());
                    let _ = file.sync_all();
                    return Ok(DaemonLockGuard {
                        file,
                        lock_path: self.daemon_lock_path.clone(),
                        dev: fd_meta.dev(),
                        ino: fd_meta.ino(),
                    });
                }
            }
            // Path was unlinked or replaced between open() and flock(); drop `file` and retry.
        }

        Err(Err(format!(
            "Failed to acquire daemon lock {}: lock file was concurrently unlinked or replaced",
            self.daemon_lock_path.display()
        )))
    }

    /// Acquires an exclusive `flock` on `self.daemon_lock_path` (mode `0600`) for the daemon's lifetime.
    /// - If another **daemon** holds the lock (`"daemon <pid>"`), returns `Err` immediately so `cmd_daemon` exits 75.
    /// - If a short root `direct-apply` holds the lock (`"direct-apply <pid>"`), waits and retries (logging every ~10 s,
    ///   never giving up) until the direct-apply releases it, then acquires the lock (Round 5 Fix 3, finding #3).
    pub fn acquire_daemon_lock(&self) -> Result<DaemonLockGuard, String> {
        let start = std::time::Instant::now();
        let mut last_log = std::time::Instant::now();
        loop {
            match self.try_acquire_lock_with_role("daemon") {
                Ok(guard) => return Ok(guard),
                Err(Ok(LockHolderKind::Daemon(holder))) => {
                    return Err(format!(
                        "cpu-adjust daemon is already running ({} holds lock on {})",
                        holder,
                        self.daemon_lock_path.display()
                    ));
                }
                Err(Ok(LockHolderKind::DirectApply(holder))) => {
                    if last_log.elapsed() >= std::time::Duration::from_secs(10) {
                        eprintln!(
                            "[cpu-adjust] Waiting for short {} on {} to finish ({:.0}s elapsed)...",
                            holder,
                            self.daemon_lock_path.display(),
                            start.elapsed().as_secs_f32()
                        );
                        last_log = std::time::Instant::now();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(Ok(LockHolderKind::Unknown)) => {
                    if last_log.elapsed() >= std::time::Duration::from_secs(10) {
                        eprintln!(
                            "[cpu-adjust] Waiting for transient lock holder on {} to finish ({:.0}s elapsed)...",
                            self.daemon_lock_path.display(),
                            start.elapsed().as_secs_f32()
                        );
                        last_log = std::time::Instant::now();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(Err(fatal_err)) => return Err(fatal_err),
            }
        }
    }

    /// Acquires the liveness lock for a short root direct-apply operation (Round 5 Fix 3, finding #3).
    /// - If a **daemon** holds the lock, returns `DirectApplyLockOutcome::DaemonRunning` immediately.
    /// - If another **direct-apply** holds the lock, waits up to `2s` before reporting `BusyDirectApply`,
    ///   never falsely claiming a daemon is running when none is.
    pub fn acquire_direct_apply_lock(&self) -> DirectApplyLockOutcome {
        if !self.has_smu_privilege() {
            return DirectApplyLockOutcome::Unprivileged;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2_000);
        loop {
            match self.try_acquire_lock_with_role("direct-apply") {
                Ok(guard) => return DirectApplyLockOutcome::Acquired(guard),
                Err(Ok(LockHolderKind::Daemon(_))) => {
                    return DirectApplyLockOutcome::DaemonRunning;
                }
                Err(Ok(LockHolderKind::DirectApply(holder))) => {
                    if std::time::Instant::now() >= deadline {
                        return DirectApplyLockOutcome::BusyDirectApply(format!(
                            "Another root direct-apply ({}) is currently holding {} (no daemon running)",
                            holder,
                            self.daemon_lock_path.display()
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(Ok(LockHolderKind::Unknown)) => {
                    if std::time::Instant::now() >= deadline {
                        return DirectApplyLockOutcome::BusyDirectApply(format!(
                            "Another root direct-apply is currently holding {} (no daemon running)",
                            self.daemon_lock_path.display()
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(Err(e)) => return DirectApplyLockOutcome::BusyDirectApply(e),
            }
        }
    }

    /// Returns recorded `(Mailbox, op, args)` commands when running with a test mock mailbox.
    #[cfg(test)]
    pub fn recorded_commands(&self) -> Vec<(Mailbox, u32, [u32; 6])> {
        self.mock_mailbox
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()).commands.clone())
            .unwrap_or_default()
    }

    /// Clears recorded mock SMU commands in tests.
    #[cfg(test)]
    pub fn clear_recorded_commands(&self) {
        if let Some(ref m) = self.mock_mailbox {
            m.lock().unwrap_or_else(|e| e.into_inner()).commands.clear();
        }
    }

    /// Configures a mock SMU command opcode to fail with `RejectedPrereq` in tests.
    #[cfg(test)]
    pub fn fail_smu_command(&self, op: u32) {
        if let Some(ref m) = self.mock_mailbox {
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .fail_ops
                .insert(op);
        }
    }

    /// Configures `SetDldoPsmMargin` (`0x06`) on a specific `(ccd, core)` to fail with `RejectedPrereq` in tests.
    #[cfg(test)]
    pub fn set_fail_06_target(&self, ccd: u8, core: u8, fail: bool) {
        if let Some(ref m) = self.mock_mailbox {
            let mut lock = m.lock().unwrap_or_else(|e| e.into_inner());
            if fail {
                lock.fail_06_targets.insert((ccd, core));
            } else {
                lock.fail_06_targets.remove(&(ccd, core));
            }
        }
    }

    /// Configures `GetDldoPsmMargin` (`0xD5`) on a specific `(ccd, core)` to fail with `RejectedBusy` in tests.
    #[cfg(test)]
    pub fn set_fail_d5_target(&self, ccd: u8, core: u8, fail: bool) {
        if let Some(ref m) = self.mock_mailbox {
            let mut lock = m.lock().unwrap_or_else(|e| e.into_inner());
            if fail {
                lock.fail_d5_targets.insert((ccd, core));
            } else {
                lock.fail_d5_targets.remove(&(ccd, core));
            }
        }
    }

    /// Configures a mock firmware PPT clamp (in watts) for `RSMU_SET_PPT_FAST_LIMIT` in tests.
    #[cfg(test)]
    pub fn set_mock_ppt_clamp(&self, clamp_w: Option<u32>) {
        if let Some(ref m) = self.mock_mailbox {
            m.lock().unwrap_or_else(|e| e.into_inner()).ppt_clamp_w = clamp_w;
        }
    }

    /// Returns whether this handle is allowed to read privileged SMU registers (root or test mock).
    pub fn has_smu_privilege(&self) -> bool {
        self.mock_mailbox.is_some() || is_effective_root()
    }

    pub fn num_cores(&self) -> usize {
        detect_num_cores_from(&self.cpu_dir)
    }

    pub fn cpu_model_name(&self) -> String {
        detect_cpu_model_name_from(&self.cpuinfo_path, self.num_cores())
    }

    pub fn board_name(&self) -> String {
        detect_board_name_from(&self.dmi_dir)
    }

    /// Checks whether `drv_version` is present in `base_dir`.
    pub fn is_driver_loaded(&self) -> bool {
        self.base_dir.join("drv_version").exists()
    }

    /// Ensures the `ryzen_smu` kernel module is loaded using `modprobe ryzen_smu` only (never `insmod`).
    pub fn ensure_driver_loaded(&self) -> Result<(), String> {
        if self.is_driver_loaded() {
            return Ok(());
        }

        // Only invoke `modprobe ryzen_smu` when operating against the real kernel sysfs path as root
        if self.base_dir == Path::new(SYSFS_SMU_DIR) && is_effective_root() {
            if let Ok(status) = Command::new("modprobe").arg("ryzen_smu").status() {
                if status.success() && self.is_driver_loaded() {
                    return Ok(());
                }
            }
        }

        Err(format!(
            "ryzen_smu driver is not loaded ({} missing); install via DKMS and load with 'modprobe ryzen_smu'",
            self.base_dir.display()
        ))
    }

    /// Reads and validates SMU driver metadata and CPU family safety gates.
    pub fn read_info(&self) -> Result<SmuInfo, String> {
        let drv_version = self.read_trimmed("drv_version")?;
        if drv_version != EXPECTED_DRV_VERSION {
            return Err(format!(
                "Unsupported ryzen_smu drv_version '{}', expected '{}'",
                drv_version, EXPECTED_DRV_VERSION
            ));
        }

        let smu_version = self.read_trimmed("version")?;
        let codename_str = self.read_trimmed("codename")?;
        let codename: u32 = codename_str
            .parse()
            .map_err(|e| format!("Invalid codename '{}': {}", codename_str, e))?;

        let expected_family = match codename {
            CODENAME_RAPHAEL => ZEN4_CPU_FAMILY,
            CODENAME_GRANITERIDGE => ZEN5_CPU_FAMILY,
            _ => {
                return Err(format!(
                    "Safety gate: unsupported CPU codename {} ({}); supported: Raphael (20), Granite Ridge (23)",
                    codename,
                    codename_display_name(codename)
                ));
            }
        };

        if let Ok(cpuinfo) = fs::read_to_string(&self.cpuinfo_path) {
            for line in cpuinfo.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim() == "cpu family" {
                        let fam: u32 = v.trim().parse().map_err(|e| {
                            format!(
                                "Invalid cpu family '{}' in {}: {}",
                                v.trim(),
                                self.cpuinfo_path.display(),
                                e
                            )
                        })?;
                        if fam != expected_family {
                            return Err(format!(
                                "Safety gate: expected CPU family {} for {} (codename {}), found {}",
                                expected_family,
                                codename_display_name(codename),
                                codename,
                                fam
                            ));
                        }
                        break;
                    }
                }
            }
        }

        let mp1_str = self.read_trimmed("mp1_if_version")?;
        let mp1_if_version: u32 = mp1_str
            .parse()
            .map_err(|e| format!("Invalid mp1_if_version '{}': {}", mp1_str, e))?;

        Ok(SmuInfo {
            drv_version,
            smu_version,
            codename,
            mp1_if_version,
        })
    }

    /// Performs the driver version, codename (Raphael 20 / Granite Ridge 23), and matching CPU family
    /// safety checks once and returns a `VerifiedSmu` handle required by every SMU write method.
    pub fn verify(&self) -> Result<VerifiedSmu, String> {
        self.ensure_driver_loaded()?;
        let info = self.read_info()?;
        Ok(VerifiedSmu {
            smu: self.clone(),
            info,
        })
    }

    fn read_trimmed(&self, file: &str) -> Result<String, String> {
        let path = self.base_dir.join(file);
        fs::read_to_string(&path)
            .map(|s| s.trim().to_string())
            .map_err(|e| format!("Failed to read {}: {}", path.display(), e))
    }

    /// Sends a 6-argument command to the specified SMU mailbox (`rsmu_cmd` or `mp1_smu_cmd`)
    /// and updates `args` with the response arguments when `SmuStatus::Ok` is returned.
    /// Private to `smu` module: callers outside must obtain a `VerifiedSmu` via `smu.verify()`.
    fn send_command(
        &self,
        mailbox: Mailbox,
        op: u32,
        args: &mut [u32; 6],
    ) -> Result<SmuStatus, String> {
        if let Some(ref mock) = self.mock_mailbox {
            let mut m = mock.lock().unwrap_or_else(|e| e.into_inner());
            m.commands.push((mailbox, op, *args));
            if m.fail_ops.contains(&op) {
                return Ok(SmuStatus::RejectedPrereq);
            }
            if mailbox == Mailbox::Rsmu {
                match op {
                    cmd::RSMU_SET_DLDO_PSM_MARGIN => {
                        let (ccd, core) = decode_core_margin_target(args[0]);
                        if m.fail_06_targets.contains(&(ccd, core)) {
                            return Ok(SmuStatus::RejectedPrereq);
                        }
                        let margin = decode_core_margin(args[0]);
                        m.core_margins.insert((ccd, core), margin);
                    }
                    cmd::RSMU_SET_ALL_DLDO_PSM_MARGIN => {
                        let margin = decode_core_margin(args[0]);
                        for ccd in 0..2u8 {
                            for core in 0..8u8 {
                                m.core_margins.insert((ccd, core), margin);
                            }
                        }
                    }
                    cmd::RSMU_GET_DLDO_PSM_MARGIN => {
                        let (ccd, core) = decode_core_margin_target(args[0]);
                        if m.fail_d5_targets.contains(&(ccd, core)) {
                            return Ok(SmuStatus::RejectedBusy);
                        }
                        let margin = m.core_margins.get(&(ccd, core)).copied().unwrap_or(0);
                        args[0] = encode_core_margin_arg(ccd, 0, core, margin);
                    }
                    cmd::RSMU_SET_GFX_DLDO_PSM_MARGIN => {
                        m.gfx_margin = decode_core_margin(args[0]);
                    }
                    cmd::RSMU_GET_GFX_DLDO_PSM_MARGIN => {
                        args[0] = encode_all_core_margin_arg(m.gfx_margin);
                    }
                    cmd::RSMU_SET_FIT_LIMIT_SCALAR => {
                        m.pbo_scalar = args[0];
                    }
                    cmd::RSMU_GET_FIT_LIMIT_SCALAR => {
                        args[0] = m.pbo_scalar.max(1);
                    }
                    cmd::RSMU_SET_PPT_FAST_LIMIT
                    | cmd::RSMU_SET_TDC_VDD_LIMIT
                    | cmd::RSMU_SET_EDC_VDD_LIMIT
                    | cmd::RSMU_SET_TCTL_MAX => {
                        let pm_path = self.base_dir.join("pm_table");
                        if let Ok(mut bytes) = fs::read(&pm_path) {
                            let (idx, val_f32) = match op {
                                cmd::RSMU_SET_PPT_FAST_LIMIT => {
                                    let req_w = (args[0] as f32) / 1000.0;
                                    let eff_w = match m.ppt_clamp_w {
                                        Some(cap) => req_w.min(cap as f32),
                                        None => req_w,
                                    };
                                    (2usize, eff_w)
                                }
                                cmd::RSMU_SET_TDC_VDD_LIMIT => (8usize, (args[0] as f32) / 1000.0),
                                cmd::RSMU_SET_TCTL_MAX => (10usize, args[0] as f32),
                                cmd::RSMU_SET_EDC_VDD_LIMIT => {
                                    let pm_ver = fs::read(self.base_dir.join("pm_table_version"))
                                        .ok()
                                        .filter(|b| b.len() >= 4)
                                        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                                        .unwrap_or(PM_TABLE_VERSION_RAPHAEL);
                                    let edc_idx = if (pm_ver >> 16) == 0x0062 { 63 } else { 61 };
                                    (edc_idx, (args[0] as f32) / 1000.0)
                                }
                                _ => (0, 0.0),
                            };
                            if idx > 0 && bytes.len() >= (idx + 1) * 4 {
                                bytes[idx * 4..(idx + 1) * 4]
                                    .copy_from_slice(&val_f32.to_le_bytes());
                                let _ = fs::write(&pm_path, &bytes);
                            }
                        }
                    }
                    _ => {}
                }
            }
            return Ok(SmuStatus::Ok);
        }

        let _guard = SMU_CMD_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let args_path = self.base_dir.join("smu_args");
        let cmd_path = self.base_dir.join(mailbox.cmd_filename());

        let mut args_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&args_path)
            .map_err(|e| {
                format!(
                    "Failed to open {} (root required): {}",
                    args_path.display(),
                    e
                )
            })?;

        unsafe {
            flock(args_file.as_raw_fd(), LOCK_EX);
        }

        let result = (|| {
            let mut cmd_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&cmd_path)
                .map_err(|e| {
                    format!(
                        "Failed to open {} (root required): {}",
                        cmd_path.display(),
                        e
                    )
                })?;

            let mut raw_args = [0u8; 24];
            for (i, &val) in args.iter().enumerate() {
                raw_args[i * 4..(i + 1) * 4].copy_from_slice(&val.to_le_bytes());
            }
            args_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| format!("Seek smu_args failed: {}", e))?;
            args_file
                .write_all(&raw_args)
                .map_err(|e| format!("Write smu_args failed: {}", e))?;

            cmd_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| format!("Seek {} failed: {}", cmd_path.display(), e))?;
            cmd_file.write_all(&op.to_le_bytes()).map_err(|e| {
                format!(
                    "Write {} (op 0x{:02X}) failed: {}",
                    cmd_path.display(),
                    op,
                    e
                )
            })?;

            let mut rsp_buf = [0u8; 4];
            cmd_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| format!("Seek {} for read failed: {}", cmd_path.display(), e))?;
            cmd_file
                .read_exact(&mut rsp_buf)
                .map_err(|e| format!("Read status from {} failed: {}", cmd_path.display(), e))?;

            let status = SmuStatus::from_raw(u32::from_le_bytes(rsp_buf));
            if status == SmuStatus::Ok {
                let mut out_buf = [0u8; 24];
                args_file
                    .seek(SeekFrom::Start(0))
                    .map_err(|e| format!("Seek smu_args for read failed: {}", e))?;
                args_file
                    .read_exact(&mut out_buf)
                    .map_err(|e| format!("Read response smu_args failed: {}", e))?;
                for i in 0..6 {
                    let mut word = [0u8; 4];
                    word.copy_from_slice(&out_buf[i * 4..(i + 1) * 4]);
                    args[i] = u32::from_le_bytes(word);
                }
            }

            Ok(status)
        })();

        unsafe {
            flock(args_file.as_raw_fd(), LOCK_UN);
        }

        result
    }

    /// Collects `SmuAdvancedTelemetry` from `base_dir` and `PmTableTelemetry`.
    /// Only reads `pm_table` or sends RSMU/SMN queries when `verified` is `Some(&VerifiedSmu)`.
    pub fn read_smu_advanced_telemetry(
        &self,
        verified: Option<&VerifiedSmu>,
        cfg_tdc_soc: Option<u32>,
        cfg_edc_soc: Option<u32>,
        cfg_ramp: Option<u32>,
    ) -> SmuAdvancedTelemetry {
        let active = verified.is_some();
        let pm = verified.and_then(|v| v.read_pm_table().ok());

        let privileged = self.has_smu_privilege();
        let gfx_co_margin = if privileged {
            verified.and_then(|v| v.get_gfx_co_margin().ok())
        } else {
            None
        };
        let pbo_scalar = if privileged {
            verified.and_then(|v| v.get_pbo_scalar().ok())
        } else {
            None
        };

        let fclk_mhz = pm.as_ref().map(|p| p.fclk_mhz).filter(|&v| v > 100.0);
        let uclk_mhz = pm.as_ref().map(|p| p.uclk_mhz).filter(|&v| v > 100.0);
        let mclk_mhz = pm
            .as_ref()
            .map(|p| p.mclk_mhz)
            .filter(|&v| v > 100.0)
            .or_else(|| {
                if privileged {
                    verified
                        .and_then(|v| v.read_smn_register(0x0005_0200).ok())
                        .map(|reg| ((reg & 0x7F) as f32) * (100.0 / 3.0))
                        .filter(|&v| v > 100.0)
                } else {
                    None
                }
            });
        let vddcr_soc_v = pm.as_ref().map(|p| p.vddcr_soc_v).filter(|&v| v > 0.1);
        let coupled_mode = match (uclk_mhz, mclk_mhz) {
            (Some(u), Some(m)) => (u - m).abs() < 50.0,
            _ => true,
        };

        SmuAdvancedTelemetry {
            active,
            gfx_co_margin,
            pbo_scalar,
            tdc_soc_limit_a: cfg_tdc_soc,
            edc_soc_limit_a: cfg_edc_soc,
            prochot_ramp_ms: cfg_ramp,
            fclk_mhz,
            uclk_mhz,
            mclk_mhz,
            vddcr_soc_v,
            coupled_mode,
        }
    }
}

/// Verified SMU handle that guarantees `ryzen_smu` v0.1.7 and supported codename/CPU family
/// checks (Raphael/Zen 4 or Granite Ridge/Zen 5) have passed before ANY RSMU/MP1/SMN opcode or PM table read can be issued.
pub struct VerifiedSmu {
    smu: RyzenSmu,
    info: SmuInfo,
}

impl VerifiedSmu {
    pub fn info(&self) -> &SmuInfo {
        &self.info
    }

    /// Reads the live SMU PM Table from `base_dir/pm_table`.
    /// Requires a `VerifiedSmu` handle and validates `pm_table_version` against supported Raphael / Granite Ridge layouts.
    pub fn read_pm_table(&self) -> Result<PmTableTelemetry, String> {
        let _guard = SMU_CMD_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let ver_path = self.smu.base_dir.join("pm_table_version");
        let tbl_path = self.smu.base_dir.join("pm_table");

        let ver_bytes = fs::read(&ver_path)
            .map_err(|e| format!("Failed to read {}: {}", ver_path.display(), e))?;
        if ver_bytes.len() < 4 {
            return Err("pm_table_version shorter than 4 bytes".to_string());
        }
        let pm_version =
            u32::from_le_bytes([ver_bytes[0], ver_bytes[1], ver_bytes[2], ver_bytes[3]]);

        let raw_table = fs::read(&tbl_path)
            .map_err(|e| format!("Failed to read {}: {}", tbl_path.display(), e))?;

        parse_pm_table_bytes(pm_version, &raw_table)
    }

    /// Reads the current Curve Optimizer margin for a single core via RSMU `0xD5` (`GetDldoPsmMargin`).
    /// Requires an unambiguous 8-enabled-cores-per-CCD topology.
    pub fn get_core_co_margin(&self, core: u8) -> Result<i16, String> {
        let mapping = validate_per_core_co_topology_from(&self.smu.cpu_dir)?;
        if (core as usize) >= mapping.len() {
            return Err(format!(
                "Core index {} out of range (0..{})",
                core,
                mapping.len().saturating_sub(1)
            ));
        }
        let (ccd, core_in_ccd) = mapping[core as usize];
        let mut args = [0u32; 6];
        args[0] = encode_core_margin_arg(ccd, 0, core_in_ccd, 0);
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_GET_DLDO_PSM_MARGIN, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU GetDldoPsmMargin (0xD5) for core {} failed: {}",
                core,
                status.description()
            ));
        }
        Ok(decode_core_margin(args[0]))
    }

    /// Reads all cores' Curve Optimizer margins from the SMU.
    pub fn get_all_core_co_margins(&self) -> Result<Vec<i16>, String> {
        let mapping = validate_per_core_co_topology_from(&self.smu.cpu_dir)?;
        let mut margins = Vec::with_capacity(mapping.len());
        for core in 0..mapping.len() {
            margins.push(self.get_core_co_margin(core as u8)?);
        }
        Ok(margins)
    }

    /// Reads the current iGPU (GFX) Curve Optimizer margin via RSMU `0xD6` (`GetGfxDldoPsmMargin`).
    pub fn get_gfx_co_margin(&self) -> Result<i16, String> {
        let mut args = [0u32; 6];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_GET_GFX_DLDO_PSM_MARGIN, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU GetGfxDldoPsmMargin (0xD6) failed: {}",
                status.description()
            ));
        }
        Ok(decode_core_margin(args[0]))
    }

    /// Reads the current PBO FIT Scalar (`1..=10`) via RSMU `0x6D` (`GetPBOScalar`).
    pub fn get_pbo_scalar(&self) -> Result<u32, String> {
        let mut args = [0u32; 6];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_GET_FIT_LIMIT_SCALAR, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU GetFITLimitScalar (0x6D) failed: {}",
                status.description()
            ));
        }
        let raw = args[0];
        if (1..=10).contains(&raw) {
            return Ok(raw);
        }
        if (100..=1000).contains(&raw) {
            return Ok((raw / 100).clamp(1, 10));
        }
        let as_f = f32::from_bits(raw);
        if as_f.is_finite() && (1.0..=10.5).contains(&as_f) {
            return Ok(as_f.round() as u32);
        }
        Ok(1)
    }

    /// Reads a 32-bit SMN register via `base_dir/smn` (writes 32-bit address, reads 32-bit value).
    pub fn read_smn_register(&self, address: u32) -> Result<u32, String> {
        let _guard = SMU_CMD_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let smn_path = self.smu.base_dir.join("smn");
        let mut smn_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&smn_path)
            .map_err(|e| {
                format!(
                    "Failed to open {} (root required): {}",
                    smn_path.display(),
                    e
                )
            })?;

        unsafe {
            flock(smn_file.as_raw_fd(), LOCK_EX);
        }

        let res = (|| {
            smn_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| format!("Seek smn failed: {}", e))?;
            smn_file
                .write_all(&address.to_le_bytes())
                .map_err(|e| format!("Write smn address 0x{:08X} failed: {}", address, e))?;
            smn_file
                .seek(SeekFrom::Start(0))
                .map_err(|e| format!("Seek smn for read failed: {}", e))?;
            let mut buf = [0u8; 4];
            smn_file
                .read_exact(&mut buf)
                .map_err(|e| format!("Read smn value at 0x{:08X} failed: {}", address, e))?;
            Ok(u32::from_le_bytes(buf))
        })();

        unsafe {
            flock(smn_file.as_raw_fd(), LOCK_UN);
        }

        res
    }

    /// Sets the Curve Optimizer margin for a single physical core and verifies via readback.
    /// Refuses if the CPU topology does not have all 8 cores enabled per active CCD.
    pub fn set_core_co_margin(&self, core: u8, margin: i16) -> Result<i16, String> {
        let mapping = validate_per_core_co_topology_from(&self.smu.cpu_dir)?;
        if (core as usize) >= mapping.len() {
            return Err(format!(
                "Core index {} out of range (0..{})",
                core,
                mapping.len().saturating_sub(1)
            ));
        }
        if !(-50..=10).contains(&margin) {
            return Err(format!(
                "Curve Optimizer margin {} for core {} is outside safe bounds [-50, 10]",
                margin, core
            ));
        }

        let (ccd, core_in_ccd) = mapping[core as usize];
        let encoded = encode_core_margin_arg(ccd, 0, core_in_ccd, margin);

        let mut rsmu_args = [encoded, 0, 0, 0, 0, 0];
        let rsmu_status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_DLDO_PSM_MARGIN, &mut rsmu_args)?;
        if rsmu_status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetDldoPsmMargin (0x06) on core {} failed: {}",
                core,
                rsmu_status.description()
            ));
        }

        let mut mp1_args = [encoded, 0, 0, 0, 0, 0];
        let _ = self
            .smu
            .send_command(Mailbox::Mp1, cmd::MP1_SET_DLDO_PSM_MARGIN, &mut mp1_args);

        let readback = self.get_core_co_margin(core)?;
        if readback != margin {
            return Err(format!(
                "Core {} CO readback mismatch: wrote {}, read back {}",
                core, margin, readback
            ));
        }

        Ok(readback)
    }

    /// Sets the same Curve Optimizer margin across all cores (`RSMU_SET_ALL_DLDO_PSM_MARGIN` `0x07`).
    /// Works on all Raphael parts (including 6-core-per-CCD SKUs). Verifies per-core readback when
    /// the topology has all 8 cores enabled per CCD.
    pub fn set_all_core_co_margin(&self, margin: i16) -> Result<Vec<i16>, String> {
        if !(-50..=10).contains(&margin) {
            return Err(format!(
                "Curve Optimizer margin {} is outside safe bounds [-50, 10]",
                margin
            ));
        }

        let encoded = encode_all_core_margin_arg(margin);
        let mut rsmu_args = [encoded, 0, 0, 0, 0, 0];
        let rsmu_status = self.smu.send_command(
            Mailbox::Rsmu,
            cmd::RSMU_SET_ALL_DLDO_PSM_MARGIN,
            &mut rsmu_args,
        )?;
        if rsmu_status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetAllDldoPsmMargin (0x07) failed: {}",
                rsmu_status.description()
            ));
        }

        let mut mp1_args = [encoded, 0, 0, 0, 0, 0];
        let _ = self.smu.send_command(
            Mailbox::Mp1,
            cmd::MP1_SET_ALL_DLDO_PSM_MARGIN,
            &mut mp1_args,
        );

        if validate_per_core_co_topology_from(&self.smu.cpu_dir).is_ok() {
            let readback = self.get_all_core_co_margins()?;
            for (idx, &rb) in readback.iter().enumerate() {
                if rb != margin {
                    return Err(format!(
                        "All-core CO readback mismatch on core {}: wrote {}, read back {}",
                        idx, margin, rb
                    ));
                }
            }
            Ok(readback)
        } else {
            Ok(vec![margin; self.smu.num_cores()])
        }
    }

    /// Sets the maximum thermal limit (`TctlMax`) in degrees Celsius (e.g. `90`).
    pub fn set_tctl_max(&self, temp_c: u32) -> Result<(), String> {
        if !(45..=95).contains(&temp_c) {
            return Err(format!(
                "Thermal limit {}°C is outside safe bounds [45°C, 95°C]",
                temp_c
            ));
        }

        let mut rsmu_args = [temp_c, 0, 0, 0, 0, 0];
        let rsmu_status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_TCTL_MAX, &mut rsmu_args)?;
        if rsmu_status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetTctlMax (0x59) failed: {}",
                rsmu_status.description()
            ));
        }

        let mut mp1_args = [temp_c, 0, 0, 0, 0, 0];
        let _ = self
            .smu
            .send_command(Mailbox::Mp1, cmd::MP1_SET_TCTL_MAX, &mut mp1_args);

        Ok(())
    }

    /// Sets Package Power Tracking (PPT) fast limit in Watts.
    pub fn set_ppt_limit_watts(&self, watts: u32) -> Result<(), String> {
        if !(35..=230).contains(&watts) {
            return Err(format!(
                "PPT limit {}W is outside safe bounds [35W, 230W]",
                watts
            ));
        }
        let mw = watts * 1000;
        let mut args = [mw, 0, 0, 0, 0, 0];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_PPT_FAST_LIMIT, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetFastLimit (0x56) failed: {}",
                status.description()
            ));
        }
        let mut mp1_args = [mw, 0, 0, 0, 0, 0];
        let _ = self
            .smu
            .send_command(Mailbox::Mp1, cmd::MP1_SET_PPT_FAST_LIMIT, &mut mp1_args);
        Ok(())
    }

    /// Sets TDC limit in Amps.
    pub fn set_tdc_limit_amps(&self, amps: u32) -> Result<(), String> {
        if !(20..=180).contains(&amps) {
            return Err(format!(
                "TDC limit {}A is outside safe bounds [20A, 180A]",
                amps
            ));
        }
        let ma = amps * 1000;
        let mut args = [ma, 0, 0, 0, 0, 0];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_TDC_VDD_LIMIT, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetTDCVDDLimit (0x57) failed: {}",
                status.description()
            ));
        }
        let mut mp1_args = [ma, 0, 0, 0, 0, 0];
        let _ = self
            .smu
            .send_command(Mailbox::Mp1, cmd::MP1_SET_TDC_VDD_LIMIT, &mut mp1_args);
        Ok(())
    }

    /// Sets EDC limit in Amps.
    pub fn set_edc_limit_amps(&self, amps: u32) -> Result<(), String> {
        if !(30..=250).contains(&amps) {
            return Err(format!(
                "EDC limit {}A is outside safe bounds [30A, 250A]",
                amps
            ));
        }
        let ma = amps * 1000;
        let mut args = [ma, 0, 0, 0, 0, 0];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_EDC_VDD_LIMIT, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetEDCVDDLimit (0x58) failed: {}",
                status.description()
            ));
        }
        let mut mp1_args = [ma, 0, 0, 0, 0, 0];
        let _ = self
            .smu
            .send_command(Mailbox::Mp1, cmd::MP1_SET_EDC_VDD_LIMIT, &mut mp1_args);
        Ok(())
    }

    /// Sets the iGPU (GFX) Curve Optimizer margin via RSMU `0x08` (`SetGfxDldoPsmMargin`, range `[-30, 10]`).
    pub fn set_gfx_co_margin(&self, margin: i16) -> Result<i16, String> {
        if !(-30..=10).contains(&margin) {
            return Err(format!(
                "iGPU Curve Optimizer margin {} is outside safe bounds [-30, 10]",
                margin
            ));
        }
        let encoded = encode_all_core_margin_arg(margin);
        let mut args = [encoded, 0, 0, 0, 0, 0];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_GFX_DLDO_PSM_MARGIN, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetGfxDldoPsmMargin (0x08) failed: {}",
                status.description()
            ));
        }
        Ok(self.get_gfx_co_margin().unwrap_or(margin))
    }

    /// Sets the SoC TDC current limit in Amps (`10..=80` A) via RSMU `0x6B` (`SetTDCSOCLimit`, in mA).
    pub fn set_tdc_soc_limit_amps(&self, amps: u32) -> Result<(), String> {
        if !(10..=80).contains(&amps) {
            return Err(format!(
                "SoC TDC limit {}A is outside safe bounds [10A, 80A]",
                amps
            ));
        }
        let ma = amps * 1000;
        let mut args = [ma, 0, 0, 0, 0, 0];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_TDC_SOC_LIMIT, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetTDCSOCLimit (0x6B) failed: {}",
                status.description()
            ));
        }
        Ok(())
    }

    /// Sets the SoC EDC peak current limit in Amps (`15..=120` A) via RSMU `0x6C` (`SetEDCSOCLimit`, in mA).
    pub fn set_edc_soc_limit_amps(&self, amps: u32) -> Result<(), String> {
        if !(15..=120).contains(&amps) {
            return Err(format!(
                "SoC EDC limit {}A is outside safe bounds [15A, 120A]",
                amps
            ));
        }
        let ma = amps * 1000;
        let mut args = [ma, 0, 0, 0, 0, 0];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_EDC_SOC_LIMIT, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetEDCSOCLimit (0x6C) failed: {}",
                status.description()
            ));
        }
        Ok(())
    }

    /// Sets the PBO FIT Limit Scalar (`1x`..`10x`) via RSMU `0x5E` (`SetFITLimitScalar`).
    pub fn set_pbo_scalar(&self, scalar: u32) -> Result<(), String> {
        if !(1..=10).contains(&scalar) {
            return Err(format!(
                "PBO FIT Scalar {}x is outside valid bounds [1x, 10x]",
                scalar
            ));
        }
        let mut args = [scalar, 0, 0, 0, 0, 0];
        let status =
            self.smu
                .send_command(Mailbox::Rsmu, cmd::RSMU_SET_FIT_LIMIT_SCALAR, &mut args)?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetFITLimitScalar (0x5E) failed: {}",
                status.description()
            ));
        }
        Ok(())
    }

    /// Sets PROCHOT Deassertion Ramp Time (`1..=100` ms) via RSMU `0x5A`.
    pub fn set_prochot_deassertion_ramp(&self, ramp_ms: u32) -> Result<(), String> {
        if !(1..=100).contains(&ramp_ms) {
            return Err(format!(
                "PROCHOT Deassertion Ramp {}ms is outside safe bounds [1, 100]",
                ramp_ms
            ));
        }
        let mut args = [ramp_ms, 0, 0, 0, 0, 0];
        let status = self.smu.send_command(
            Mailbox::Rsmu,
            cmd::RSMU_SET_PROCHOT_DEASSERTION_RAMP,
            &mut args,
        )?;
        if status != SmuStatus::Ok {
            return Err(format!(
                "RSMU SetProchotDeassertionRamp (0x5A) failed: {}",
                status.description()
            ));
        }
        Ok(())
    }
}

/// Outcome of applying a `CpuAdjustConfig` via the single shared `apply_config` implementation.
#[derive(Debug, Clone, Default)]
pub struct ApplyResult {
    pub verified_info: Option<SmuInfo>,
    pub readback_margins: Option<Vec<i16>>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl ApplyResult {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn summary(&self) -> String {
        if self.errors.is_empty() {
            if self.warnings.is_empty() {
                "ok".to_string()
            } else {
                format!("ok ({})", self.warnings.join("; "))
            }
        } else {
            self.errors.join("; ")
        }
    }
}

/// Applies `cfg` while restoring the boot baseline (`baseline`) for any field that transitioned
/// from managed (`Some`) in `prev_cfg` to unset (`None`) in `cfg` (Round 5 Fixes 1 & 2, Round 6 Fixes 1, 2 & 3).
///
/// Returns `(ApplyResult, Option<CpuAdjustConfig>)`, where the second element is the updated
/// `last_applied_config` tracking state. By Round 6 Fix 3 (conservative bookkeeping on failure),
/// if any CO or limit write returns an error (including `0xD5` readback failures after a possibly
/// successful `0x07` or `0x06` opcode), those cores/limits are recorded in `next_applied` as
/// *managed at the target value* (the union of `prev` and `cfg`), never rolled back to `prev`,
/// so a subsequent unset will restore the boot baseline.
pub fn apply_config_with_baseline(
    smu: &RyzenSmu,
    cfg: &CpuAdjustConfig,
    prev_cfg: Option<&CpuAdjustConfig>,
    baseline: Option<&BootBaseline>,
) -> (ApplyResult, Option<CpuAdjustConfig>) {
    let mut res = ApplyResult::default();

    if let Err(validation_errs) = cfg.validate() {
        for e in validation_errs {
            eprintln!("Config validation error: {}", e);
            res.errors.push(e);
        }
        return (res, prev_cfg.cloned());
    }

    let mut co_topo_valid = true;
    if cfg.has_any_co() {
        if let Err(topo_err) = validate_config_topology(cfg, &smu.cpu_dir) {
            res.errors.push(format!("curve_optimizer: {}", topo_err));
            co_topo_valid = false;
        }
    }

    let num_cores = smu.num_cores().max(1);
    let tctl_unset = cfg.tctl_max_c.is_none() && prev_cfg.and_then(|p| p.tctl_max_c).is_some();
    let ppt_unset = cfg.ppt_limit_w.is_none() && prev_cfg.and_then(|p| p.ppt_limit_w).is_some();
    let tdc_unset = cfg.tdc_limit_a.is_none() && prev_cfg.and_then(|p| p.tdc_limit_a).is_some();
    let edc_unset = cfg.edc_limit_a.is_none() && prev_cfg.and_then(|p| p.edc_limit_a).is_some();
    let unset_cores: Vec<usize> = if co_topo_valid {
        (0..num_cores)
            .filter(|&i| {
                cfg.effective_core_offset(i).is_none()
                    && prev_cfg.and_then(|p| p.effective_core_offset(i)).is_some()
            })
            .collect()
    } else {
        Vec::new()
    };
    let co_all_unset_6c = !cfg.has_any_co() && prev_cfg.map(|p| p.has_any_co()).unwrap_or(false);

    let needs_smu = (cfg.has_any_co() && co_topo_valid)
        || !unset_cores.is_empty()
        || co_all_unset_6c
        || cfg.tctl_max_c.is_some()
        || tctl_unset
        || cfg.ppt_limit_w.is_some()
        || ppt_unset
        || cfg.tdc_limit_a.is_some()
        || tdc_unset
        || cfg.edc_limit_a.is_some()
        || edc_unset
        || cfg.gfx_co_margin.is_some()
        || cfg.tdc_soc_limit_a.is_some()
        || cfg.edc_soc_limit_a.is_some()
        || cfg.pbo_scalar.is_some()
        || cfg.prochot_ramp_ms.is_some();

    let mut next_applied = cfg.clone();
    if !co_topo_valid {
        if let Some(p) = prev_cfg {
            next_applied.all_core_offset = p.all_core_offset;
            next_applied.core_offsets = p.core_offsets.clone();
            next_applied.sparse_core_offsets = p.sparse_core_offsets.clone();
        } else {
            next_applied.all_core_offset = None;
            next_applied.core_offsets.clear();
            next_applied.sparse_core_offsets.clear();
        }
    }

    if needs_smu {
        // Round 6 Fix 1: every applier must ensure the boot baseline is captured before its first
        // SMU/limit write of the boot (if neither baseline nor hw_touched exists) and that
        // `hw_touched` is created.
        let ensured_baseline = if baseline.is_none() {
            BootBaseline::ensure_before_smu_write(smu)
        } else {
            if !smu.hw_touched_path.exists() && smu.has_smu_privilege() {
                let _ = BootBaseline::write_hw_touched(&smu.hw_touched_path);
            }
            None
        };
        let eff_baseline = baseline.or(ensured_baseline.as_ref());

        match smu.verify() {
            Ok(verified) => {
                res.verified_info = Some(verified.info().clone());

                if let Some(temp_c) = cfg.tctl_max_c {
                    if let Err(e) = verified.set_tctl_max(temp_c) {
                        res.errors.push(format!("tctl_max_c: {}", e));
                        // Round 6 Fix 3: record as managed at target value (union of prev and cfg)
                        next_applied.tctl_max_c = Some(temp_c);
                    }
                } else if tctl_unset {
                    match eff_baseline.and_then(|b| b.tctl_limit_c) {
                        Some(base_tctl) => {
                            if let Err(e) = verified.set_tctl_max(base_tctl) {
                                res.errors
                                    .push(format!("tctl_max_c (restore baseline): {}", e));
                                next_applied.tctl_max_c = prev_cfg.and_then(|p| p.tctl_max_c);
                            }
                        }
                        None => {
                            res.warnings.push(
                                "tctl_max_c unset: stops managing; current value stays active until reboot (no boot baseline)"
                                    .to_string(),
                            );
                        }
                    }
                }

                if let Some(ppt) = cfg.ppt_limit_w {
                    if let Err(e) = verified.set_ppt_limit_watts(ppt) {
                        res.errors.push(format!("ppt_limit_w: {}", e));
                        next_applied.ppt_limit_w = Some(ppt);
                    }
                } else if ppt_unset {
                    match eff_baseline.and_then(|b| b.ppt_limit_w) {
                        Some(base_ppt) => {
                            if let Err(e) = verified.set_ppt_limit_watts(base_ppt) {
                                res.errors
                                    .push(format!("ppt_limit_w (restore baseline): {}", e));
                                next_applied.ppt_limit_w = prev_cfg.and_then(|p| p.ppt_limit_w);
                            }
                        }
                        None => {
                            res.warnings.push(
                                "ppt_limit_w unset: stops managing; current value stays active until reboot (no boot baseline)"
                                    .to_string(),
                            );
                        }
                    }
                }

                if let Some(tdc) = cfg.tdc_limit_a {
                    if let Err(e) = verified.set_tdc_limit_amps(tdc) {
                        res.errors.push(format!("tdc_limit_a: {}", e));
                        next_applied.tdc_limit_a = Some(tdc);
                    }
                } else if tdc_unset {
                    match eff_baseline.and_then(|b| b.tdc_limit_a) {
                        Some(base_tdc) => {
                            if let Err(e) = verified.set_tdc_limit_amps(base_tdc) {
                                res.errors
                                    .push(format!("tdc_limit_a (restore baseline): {}", e));
                                next_applied.tdc_limit_a = prev_cfg.and_then(|p| p.tdc_limit_a);
                            }
                        }
                        None => {
                            res.warnings.push(
                                "tdc_limit_a unset: stops managing; current value stays active until reboot (no boot baseline)"
                                    .to_string(),
                            );
                        }
                    }
                }

                if let Some(edc) = cfg.edc_limit_a {
                    if let Err(e) = verified.set_edc_limit_amps(edc) {
                        res.errors.push(format!("edc_limit_a: {}", e));
                        next_applied.edc_limit_a = Some(edc);
                    }
                } else if edc_unset {
                    match eff_baseline.and_then(|b| b.edc_limit_a) {
                        Some(base_edc) => {
                            if let Err(e) = verified.set_edc_limit_amps(base_edc) {
                                res.errors
                                    .push(format!("edc_limit_a (restore baseline): {}", e));
                                next_applied.edc_limit_a = prev_cfg.and_then(|p| p.edc_limit_a);
                            }
                        }
                        None => {
                            res.warnings.push(
                                "edc_limit_a unset: stops managing; current value stays active until reboot (no boot baseline)"
                                    .to_string(),
                            );
                        }
                    }
                }

                if (cfg.has_any_co() && co_topo_valid) || !unset_cores.is_empty() || co_all_unset_6c
                {
                    match validate_per_core_co_topology_from(&smu.cpu_dir) {
                        Ok(mapping) => {
                            let mut any_co_err = false;
                            // Round 5 Fix 2 (finding #4): on per-core-capable parts, NEVER apply all-core
                            // first and then per-core overrides. Use the all-core opcode ONLY when every
                            // core's effective value is identical and no core is transitioning to unset.
                            let uniform_opt = if unset_cores.is_empty() {
                                cfg.uniform_effective_core_offset(mapping.len())
                                    .ok()
                                    .flatten()
                            } else {
                                None
                            };

                            if let Some(uniform_margin) = uniform_opt {
                                match verified.set_all_core_co_margin(uniform_margin) {
                                    Ok(rbs) => res.readback_margins = Some(rbs),
                                    Err(e) => {
                                        // Round 6 Fix 3: conservative bookkeeping on failure (including
                                        // 0xD5 readback failures after a possibly successful 0x07 write).
                                        // Keep `next_applied` at `cfg`'s target values so a later unset
                                        // restores the boot baseline on all cores.
                                        res.errors.push(format!("all_core_offset: {}", e));
                                    }
                                }
                            } else {
                                let mut did_per_core = false;
                                let mut warned_no_co_baseline = false;
                                for core_idx in 0..mapping.len() {
                                    if let Some(eff_margin) = cfg.effective_core_offset(core_idx) {
                                        did_per_core = true;
                                        if let Err(e) =
                                            verified.set_core_co_margin(core_idx as u8, eff_margin)
                                        {
                                            // Round 6 Fix 3: keep `core_idx` recorded in `next_applied`
                                            // at `eff_margin` (target value in `cfg`), never rolled back to `prev`.
                                            res.errors.push(format!("core_{}: {}", core_idx, e));
                                            any_co_err = true;
                                        }
                                    } else if unset_cores.contains(&core_idx) {
                                        match eff_baseline
                                            .and_then(|b| b.core_margins.as_ref())
                                            .and_then(|m| m.get(core_idx).copied())
                                        {
                                            Some(base_margin) => {
                                                did_per_core = true;
                                                if let Err(e) = verified
                                                    .set_core_co_margin(core_idx as u8, base_margin)
                                                {
                                                    res.errors.push(format!(
                                                        "core_{} (restore baseline): {}",
                                                        core_idx, e
                                                    ));
                                                    any_co_err = true;
                                                    if let Some(prev_eff) = prev_cfg.and_then(|p| {
                                                        p.effective_core_offset(core_idx)
                                                    }) {
                                                        next_applied
                                                            .sparse_core_offsets
                                                            .insert(core_idx, prev_eff);
                                                    }
                                                }
                                            }
                                            None => {
                                                if !warned_no_co_baseline {
                                                    warned_no_co_baseline = true;
                                                    res.warnings.push(
                                                        "Curve Optimizer unset: stops managing; current value stays active until reboot (no boot baseline)"
                                                            .to_string(),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                if did_per_core && !any_co_err {
                                    if let Ok(rbs) = verified.get_all_core_co_margins() {
                                        res.readback_margins = Some(rbs);
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            // 6-core-per-CCD SKU: resolve the single uniform effective offset across all cores (#3, #5).
                            if cfg.has_any_co() && co_topo_valid {
                                match cfg.uniform_effective_core_offset(num_cores) {
                                    Ok(Some(uniform_margin)) => {
                                        match verified.set_all_core_co_margin(uniform_margin) {
                                            Ok(rbs) => res.readback_margins = Some(rbs),
                                            Err(e) => {
                                                // Round 6 Fix 3: keep `next_applied` at `cfg`'s target CO
                                                // values so a later unset restores the baseline.
                                                res.errors.push(format!(
                                                    "curve_optimizer (all-core): {}",
                                                    e
                                                ));
                                            }
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => res.errors.push(format!("curve_optimizer: {}", e)),
                                }
                            } else if !unset_cores.is_empty() || co_all_unset_6c {
                                match eff_baseline
                                    .and_then(|b| b.core_margins.as_ref())
                                    .and_then(|m| m.first().copied())
                                {
                                    Some(base_margin) => {
                                        if let Err(e) = verified.set_all_core_co_margin(base_margin)
                                        {
                                            res.errors.push(format!(
                                                "curve_optimizer (restore baseline): {}",
                                                e
                                            ));
                                            if let Some(p) = prev_cfg {
                                                next_applied.all_core_offset = p.all_core_offset;
                                                next_applied.core_offsets = p.core_offsets.clone();
                                                next_applied.sparse_core_offsets =
                                                    p.sparse_core_offsets.clone();
                                            }
                                        }
                                    }
                                    None => {
                                        res.warnings.push(
                                            "Curve Optimizer unset: stops managing; current value stays active until reboot (no boot baseline)"
                                                .to_string(),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some(gfx) = cfg.gfx_co_margin {
                    if let Err(e) = verified.set_gfx_co_margin(gfx) {
                        res.errors.push(format!("gfx_co_margin: {}", e));
                    }
                }
                if let Some(tdc_soc) = cfg.tdc_soc_limit_a {
                    if let Err(e) = verified.set_tdc_soc_limit_amps(tdc_soc) {
                        res.errors.push(format!("tdc_soc_limit_a: {}", e));
                    }
                }
                if let Some(edc_soc) = cfg.edc_soc_limit_a {
                    if let Err(e) = verified.set_edc_soc_limit_amps(edc_soc) {
                        res.errors.push(format!("edc_soc_limit_a: {}", e));
                    }
                }
                if let Some(scalar) = cfg.pbo_scalar {
                    if let Err(e) = verified.set_pbo_scalar(scalar) {
                        res.errors.push(format!("pbo_scalar: {}", e));
                    }
                }
                if let Some(ramp) = cfg.prochot_ramp_ms {
                    if let Err(e) = verified.set_prochot_deassertion_ramp(ramp) {
                        res.errors.push(format!("prochot_ramp_ms: {}", e));
                    }
                }
            }
            Err(verify_err) => {
                res.errors.push(format!("SMU verification: {}", verify_err));
                return (res, prev_cfg.cloned());
            }
        }
    }

    // Apply governor BEFORE EPP so switching to powersave unlocks non-performance EPP values
    if let Some(ref gov) = cfg.pstate_governor {
        if let Err(e) = set_amd_pstate_governor_at(&smu.cpu_dir, gov) {
            res.errors.push(format!("pstate_governor: {}", e));
        }
    }
    if let Some(ref epp) = cfg.pstate_epp {
        if let Err(e) = set_amd_pstate_epp_at(&smu.cpu_dir, epp) {
            res.errors.push(format!("pstate_epp: {}", e));
        }
    }
    if cfg.scaling_min_freq_mhz.is_some() || cfg.scaling_max_freq_mhz.is_some() {
        if let Err(e) = set_amd_pstate_freq_limits_mhz_at(
            &smu.cpu_dir,
            cfg.scaling_min_freq_mhz,
            cfg.scaling_max_freq_mhz,
        ) {
            res.errors.push(format!("scaling_freq_mhz: {}", e));
        }
    }
    if let Some(boost) = cfg.cpu_boost {
        if let Err(e) = set_amd_pstate_boost_at(&smu.cpu_dir, boost) {
            res.errors.push(format!("cpu_boost: {}", e));
        }
    }
    if let Some(dyn_epp) = cfg.dynamic_epp {
        if let Err(e) = set_amd_pstate_dynamic_epp_at(&smu.cpu_dir, dyn_epp) {
            res.errors.push(format!("dynamic_epp: {}", e));
        }
    }
    if let Some(ref dpm) = cfg.igpu_dpm_level {
        if let Err(e) = set_igpu_dpm_level_at(&smu.drm_dir, dpm) {
            res.errors.push(format!("igpu_dpm_level: {}", e));
        }
    }

    for err in &res.errors {
        eprintln!("Apply error: {}", err);
    }

    (res, Some(next_applied))
}

/// Single shared configuration apply helper used by root direct-apply across CLI, TUI, and GUI
/// (Round 6 Fix 2):
/// - Loads the persisted `last_applied` state (`boot_baseline.last_applied.toml`) and ensures the
///   boot baseline (`boot_baseline` + `hw_touched`) before the first SMU/limit write of the boot.
/// - Calls `apply_config_with_baseline` so transitions from managed to unset restore the boot
///   baseline identically in direct-apply and daemon mode.
/// - Persists the updated `last_applied` state when any SMU/limit setting is active or was previously managed.
pub fn apply_config(smu: &RyzenSmu, cfg: &CpuAdjustConfig) -> ApplyResult {
    let prev_cfg = BootBaseline::load_last_applied(smu);
    let baseline = BootBaseline::load_existing(smu);
    let (res, next_applied) =
        apply_config_with_baseline(smu, cfg, prev_cfg.as_ref(), baseline.as_ref());
    if let Some(ref applied) = next_applied {
        if prev_cfg.is_some()
            || applied.has_any_co()
            || applied.tctl_max_c.is_some()
            || applied.ppt_limit_w.is_some()
            || applied.tdc_limit_a.is_some()
            || applied.edc_limit_a.is_some()
            || applied.gfx_co_margin.is_some()
            || applied.tdc_soc_limit_a.is_some()
            || applied.edc_soc_limit_a.is_some()
            || applied.pbo_scalar.is_some()
            || applied.prochot_ramp_ms.is_some()
        {
            BootBaseline::save_last_applied(smu, applied);
        }
    }
    res
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::ops::Deref;
    use std::sync::Once;
    use std::time::{SystemTime, UNIX_EPOCH};

    static STALE_TMP_CLEANUP: Once = Once::new();

    /// RAII temporary directory guard that automatically removes its directory on `Drop` (including panics).
    #[derive(Debug)]
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn join<P: AsRef<Path>>(&self, path: P) -> PathBuf {
            self.0.join(path)
        }
    }

    impl Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub fn unique_temp_dir(label: &str) -> TempDir {
        STALE_TMP_CLEANUP.call_once(|| {
            let my_pid_prefix = format!("_{}_", std::process::id());
            if let Ok(entries) = fs::read_dir(std::env::temp_dir()) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        if name.starts_with("cpu_adjust_test_") && !name.contains(&my_pid_prefix) {
                            let _ = fs::remove_dir_all(entry.path());
                        }
                    }
                }
            }
        });

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "cpu_adjust_test_{}_{}_{}",
            label,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    pub fn populate_fake_sysfs_with_ccd_layout(
        root: &Path,
        ccd_cores: &[&[u32]],
        with_smt: bool,
        codename: u32,
    ) -> RyzenSmu {
        let total_phys: usize = ccd_cores.iter().map(|s| s.len()).sum();
        let is_granite_ridge = codename == CODENAME_GRANITERIDGE;
        let pm_ver = if is_granite_ridge {
            if ccd_cores.len() > 1 || total_phys > 8 {
                PM_TABLE_VERSION_GRANITE_RIDGE_2CCD
            } else {
                PM_TABLE_VERSION_GRANITE_RIDGE_1CCD
            }
        } else {
            PM_TABLE_VERSION_RAPHAEL
        };

        let smu = RyzenSmu::with_sysfs_root(root);
        fs::create_dir_all(&smu.base_dir).unwrap();
        fs::write(smu.base_dir.join("drv_version"), "0.1.7\n").unwrap();
        fs::write(
            smu.base_dir.join("version"),
            if is_granite_ridge {
                "98.84.0\n"
            } else {
                "84.79.224\n"
            },
        )
        .unwrap();
        fs::write(smu.base_dir.join("codename"), format!("{}\n", codename)).unwrap();
        fs::write(
            smu.base_dir.join("mp1_if_version"),
            if is_granite_ridge { "2\n" } else { "0\n" },
        )
        .unwrap();
        fs::write(smu.base_dir.join("pm_table_version"), pm_ver.to_le_bytes()).unwrap();
        let pm_bytes_len = if is_granite_ridge && (ccd_cores.len() > 1 || total_phys > 8) {
            2452
        } else {
            1704
        };
        let mut fake_pm = vec![0u8; pm_bytes_len];
        if is_granite_ridge {
            let ppt_def = if total_phys > 8 { 162.0f32 } else { 88.0f32 };
            let tdc_def = if total_phys > 8 { 120.0f32 } else { 75.0f32 };
            let edc_def = if total_phys > 8 { 180.0f32 } else { 150.0f32 };
            fake_pm[2 * 4..3 * 4].copy_from_slice(&ppt_def.to_le_bytes());
            fake_pm[8 * 4..9 * 4].copy_from_slice(&tdc_def.to_le_bytes());
            fake_pm[10 * 4..11 * 4].copy_from_slice(&95.0f32.to_le_bytes());
            fake_pm[63 * 4..64 * 4].copy_from_slice(&edc_def.to_le_bytes());
        } else {
            fake_pm[2 * 4..3 * 4].copy_from_slice(&142.0f32.to_le_bytes());
            fake_pm[8 * 4..9 * 4].copy_from_slice(&110.0f32.to_le_bytes());
            fake_pm[10 * 4..11 * 4].copy_from_slice(&95.0f32.to_le_bytes());
            fake_pm[61 * 4..62 * 4].copy_from_slice(&170.0f32.to_le_bytes());
        }
        fs::write(smu.base_dir.join("pm_table"), &fake_pm).unwrap();

        if let Some(parent) = smu.cpuinfo_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let cpuinfo_text = if is_granite_ridge {
            if total_phys == 12 {
                "processor\t: 0\ncpu family\t: 26\nmodel name\t: AMD Ryzen 9 9900X 12-Core Processor\n"
            } else if total_phys > 12 {
                "processor\t: 0\ncpu family\t: 26\nmodel name\t: AMD Ryzen 9 9950X 16-Core Processor\n"
            } else {
                "processor\t: 0\ncpu family\t: 26\nmodel name\t: AMD Ryzen 7 9700X 8-Core Processor\n"
            }
        } else {
            "processor\t: 0\ncpu family\t: 25\nmodel name\t: AMD Ryzen 7 7700X 8-Core Processor\n"
        };
        fs::write(&smu.cpuinfo_path, cpuinfo_text).unwrap();

        fs::create_dir_all(&smu.dmi_dir).unwrap();
        fs::write(smu.dmi_dir.join("board_vendor"), "ASUSTeK\n").unwrap();
        fs::write(smu.dmi_dir.join("board_name"), "ROG STRIX B650E-F\n").unwrap();
        let default_ranks: [u32; 16] = [
            191, 176, 176, 181, 196, 186, 196, 171, 190, 175, 175, 180, 195, 185, 195, 170,
        ];
        let mut phys_idx = 0usize;
        for (ccd_id, cores) in ccd_cores.iter().enumerate() {
            for &core_in_ccd in *cores {
                let rank = default_ranks.get(phys_idx).copied().unwrap_or(176);
                let sib_cpu = phys_idx + total_phys;
                let siblings_str = if with_smt {
                    format!("{},{}\n", phys_idx, sib_cpu)
                } else {
                    format!("{}\n", phys_idx)
                };

                let write_cpu_entry = |cpu_num: usize| {
                    let cdir = smu.cpu_dir.join(format!("cpu{}", cpu_num));
                    fs::create_dir_all(cdir.join("topology")).unwrap();
                    fs::create_dir_all(cdir.join("cpufreq")).unwrap();
                    fs::create_dir_all(cdir.join("acpi_cppc")).unwrap();
                    fs::create_dir_all(cdir.join("cache/index3")).unwrap();
                    fs::write(cdir.join("topology/physical_package_id"), "0\n").unwrap();
                    fs::write(cdir.join("topology/core_id"), format!("{}\n", core_in_ccd)).unwrap();
                    fs::write(cdir.join("cache/index3/id"), format!("{}\n", ccd_id)).unwrap();
                    fs::write(cdir.join("topology/thread_siblings_list"), &siblings_str).unwrap();
                    fs::write(cdir.join("acpi_cppc/highest_perf"), format!("{}\n", rank)).unwrap();
                    fs::write(
                        cdir.join("cpufreq/amd_pstate_prefcore_ranking"),
                        format!("{}\n", rank),
                    )
                    .unwrap();
                    fs::write(cdir.join("cpufreq/scaling_cur_freq"), "5450000\n").unwrap();
                };

                write_cpu_entry(phys_idx);
                if with_smt {
                    write_cpu_entry(sib_cpu);
                }
                phys_idx += 1;
            }
        }

        let pstate_dir = smu.cpu_dir.join("amd_pstate");
        fs::create_dir_all(&pstate_dir).unwrap();
        fs::write(pstate_dir.join("status"), "active\n").unwrap();
        fs::write(pstate_dir.join("prefcore"), "enabled\n").unwrap();
        fs::write(pstate_dir.join("dynamic_epp"), "disabled\n").unwrap();

        let pol0 = smu.cpu_dir.join("cpufreq/policy0");
        fs::create_dir_all(&pol0).unwrap();
        fs::write(pol0.join("scaling_driver"), "amd-pstate-epp\n").unwrap();
        fs::write(pol0.join("scaling_governor"), "powersave\n").unwrap();
        fs::write(
            pol0.join("scaling_available_governors"),
            "performance powersave\n",
        )
        .unwrap();
        fs::write(
            pol0.join("energy_performance_preference"),
            "balance_performance\n",
        )
        .unwrap();
        fs::write(
            pol0.join("energy_performance_available_preferences"),
            "default performance balance_performance balance_power power\n",
        )
        .unwrap();
        fs::write(pol0.join("scaling_min_freq"), "400000\n").unwrap();
        fs::write(pol0.join("scaling_max_freq"), "5535000\n").unwrap();
        fs::write(pol0.join("cpuinfo_min_freq"), "400000\n").unwrap();
        fs::write(pol0.join("cpuinfo_max_freq"), "5535000\n").unwrap();
        fs::write(pol0.join("amd_pstate_lowest_nonlinear_freq"), "3000000\n").unwrap();
        fs::write(pol0.join("boost"), "1\n").unwrap();

        let card_dev = smu.drm_dir.join("card1/device");
        fs::create_dir_all(&card_dev).unwrap();
        fs::write(card_dev.join("vendor"), "0x1002\n").unwrap();
        fs::write(card_dev.join("device"), "0x164e\n").unwrap();
        fs::write(card_dev.join("power_dpm_force_performance_level"), "auto\n").unwrap();
        fs::write(card_dev.join("power_dpm_state"), "balanced\n").unwrap();
        fs::write(card_dev.join("gpu_busy_percent"), "5\n").unwrap();

        let hwmon0 = smu.hwmon_dir.join("hwmon0");
        fs::create_dir_all(&hwmon0).unwrap();
        fs::write(hwmon0.join("name"), "k10temp\n").unwrap();
        fs::write(hwmon0.join("temp1_input"), "54500\n").unwrap();

        smu
    }

    pub fn populate_fake_sysfs(root: &Path, num_cores: usize, codename: u32) -> RyzenSmu {
        let mut ccd0: Vec<u32> = Vec::new();
        let mut ccd1: Vec<u32> = Vec::new();
        for c in 0..num_cores {
            if c < 8 {
                ccd0.push(c as u32);
            } else {
                // Kernel-style raw `core_id` on CCD1 starts at 8 (8..15 for 2x8, 8..13 for 2x6)
                ccd1.push(c as u32);
            }
        }
        if ccd1.is_empty() {
            populate_fake_sysfs_with_ccd_layout(root, &[&ccd0], false, codename)
        } else {
            populate_fake_sysfs_with_ccd_layout(root, &[&ccd0, &ccd1], false, codename)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn snapshot_dir_files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut map = BTreeMap::new();
        fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            if let Ok(entries) = fs::read_dir(cur) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        walk(base, &path, out);
                    } else if let Ok(bytes) = fs::read(&path) {
                        let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
                        out.insert(rel, bytes);
                    }
                }
            }
        }
        walk(dir, dir, &mut map);
        map
    }

    #[test]
    fn test_fake_sysfs_subsystems_and_verified_smu_gate() {
        let root = unique_temp_dir("subsystems");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);

        assert_eq!(smu.num_cores(), 8);
        let board = read_board_telemetry_from(&smu.hwmon_dir);
        assert_eq!(board.tctl_c, Some(54.5));
        let pstate = read_amd_pstate_telemetry_from(&smu.cpu_dir);
        assert!(pstate.active);
        assert!(!pstate.available_epps.is_empty());
        let igpu = read_igpu_telemetry_from(&smu.drm_dir, &board);
        assert!(igpu.active);
        assert_eq!(igpu.dpm_level, "auto");

        // VerifiedSmu succeeds on codename 20 (Raphael) + family 25
        let verified = smu.verify().expect("Raphael should verify");
        assert_eq!(verified.info().codename, CODENAME_RAPHAEL);
        assert!(verified.read_pm_table().is_ok());

        // Wrong codename (19) must be rejected by verify(), apply_config(), and DaemonSharedState::step_unlocked()
        // and must issue ZERO RSMU/MP1 opcodes!
        let bad_root = unique_temp_dir("bad_codename");
        let bad_smu = populate_fake_sysfs(&bad_root, 8, 19);
        let err = bad_smu
            .verify()
            .err()
            .expect("non-Raphael codename should fail");
        assert!(err.contains("Safety gate"), "got: {}", err);

        let mut cfg_with_limits = CpuAdjustConfig::default();
        cfg_with_limits.tctl_max_c = Some(85);
        cfg_with_limits.ppt_limit_w = Some(105);
        cfg_with_limits.core_offsets = vec![-15; 8];
        let bad_apply = apply_config(&bad_smu, &cfg_with_limits);
        assert!(!bad_apply.is_ok());
        assert!(
            bad_apply.errors.iter().any(|e| e.contains("Safety gate")),
            "expected safety gate error from apply_config on non-Raphael fake, got {:?}",
            bad_apply.errors
        );
        assert!(
            bad_smu.recorded_commands().is_empty(),
            "apply_config on unverified SMU must send zero RSMU/MP1 opcodes"
        );

        let bad_cfg_path = bad_root.join("config.toml");
        cfg_with_limits.save_to_path(&bad_cfg_path).unwrap();
        let bad_state = Arc::new(Mutex::new(
            crate::server::DaemonSharedState::new_with_mtime(
                bad_smu.clone(),
                bad_cfg_path,
                cfg_with_limits,
                crate::server::file_mtime(&bad_root.join("config.toml")),
                true,
                None,
            ),
        ));
        for _ in 0..3 {
            let snap = crate::server::DaemonSharedState::step_unlocked(&bad_state, false);
            assert!(
                snap.pm_table.is_none(),
                "unverified SMU must not decode Raphael pm_table"
            );
            assert!(
                snap.apply_errors.iter().any(|e| e.contains("Safety gate")),
                "daemon step on non-Raphael fake must report safety gate error, got {:?}",
                snap.apply_errors
            );
        }
        assert!(
            bad_smu.recorded_commands().is_empty(),
            "daemon ticks on unverified SMU must send zero RSMU/MP1 opcodes"
        );

        // Unknown PM table version must be rejected cleanly by read_pm_table()
        fs::write(
            smu.base_dir.join("pm_table_version"),
            0x0060_0100u32.to_le_bytes(),
        )
        .unwrap();
        assert!(
            verified.read_pm_table().is_err(),
            "unknown PM table version must be rejected"
        );

        // SMN register read via VerifiedSmu in temp dir
        let smn_file = smu.base_dir.join("smn");
        fs::write(&smn_file, 0x0005_0254u32.to_le_bytes()).unwrap();
        assert_eq!(
            verified.read_smn_register(0x0005_0254).unwrap(),
            0x0005_0254
        );

        // Granite Ridge (codename 23 + cpu family 26) verifies cleanly, and mismatched
        // (codename 23, family 25) or (codename 20, family 26) are rejected by the safety gate.
        let gr_root = unique_temp_dir("granite_ridge_gate");
        let gr_smu = populate_fake_sysfs(&gr_root, 12, CODENAME_GRANITERIDGE);
        let gr_verified = gr_smu
            .verify()
            .expect("Granite Ridge (23, fam 26) should verify");
        assert_eq!(gr_verified.info().codename, CODENAME_GRANITERIDGE);
        let gr_pm = gr_verified
            .read_pm_table()
            .expect("Granite Ridge PM table should parse");
        assert_eq!(gr_pm.pm_version, PM_TABLE_VERSION_GRANITE_RIDGE_2CCD);
        assert_eq!(gr_pm.ppt_limit_w, 162.0);
        assert_eq!(gr_pm.tdc_limit_a, 120.0);
        assert_eq!(gr_pm.edc_limit_a, 180.0);

        fs::write(
            &gr_smu.cpuinfo_path,
            "processor\t: 0\ncpu family\t: 25\nmodel name\t: Mismatched Family\n",
        )
        .unwrap();
        let mismatch_gr = gr_smu
            .verify()
            .err()
            .expect("(23, fam 25) must fail safety gate");
        assert!(mismatch_gr.contains("Safety gate"), "got: {}", mismatch_gr);

        fs::write(
            gr_smu.base_dir.join("codename"),
            format!("{}\n", CODENAME_RAPHAEL),
        )
        .unwrap();
        fs::write(
            &gr_smu.cpuinfo_path,
            "processor\t: 0\ncpu family\t: 26\nmodel name\t: Mismatched Family\n",
        )
        .unwrap();
        let mismatch_raph = gr_smu
            .verify()
            .err()
            .expect("(20, fam 26) must fail safety gate");
        assert!(
            mismatch_raph.contains("Safety gate"),
            "got: {}",
            mismatch_raph
        );
    }

    #[test]
    fn test_topology_mapping_1x8_2x8_1x6_2x6_with_smt_and_offline_cpus() {
        // 1. 1x8 (7700X) with SMT siblings (cpu0..cpu15) + offline cpu15 (missing topology/core_id)
        let root_1x8 = unique_temp_dir("topo_1x8_smt");
        let smu_1x8 = populate_fake_sysfs_with_ccd_layout(
            &root_1x8,
            &[&[0, 1, 2, 3, 4, 5, 6, 7]],
            true,
            CODENAME_RAPHAEL,
        );
        // Simulate offline CPU dir cpu99 with no topology/core_id
        fs::create_dir_all(smu_1x8.cpu_dir.join("cpu99")).unwrap();
        fs::write(smu_1x8.cpu_dir.join("cpu99/online"), "0\n").unwrap();
        assert_eq!(smu_1x8.num_cores(), 8);
        let verified_1x8 = smu_1x8.verify().unwrap();
        assert_eq!(verified_1x8.set_core_co_margin(4, -15).unwrap(), -15);
        let cmds_1x8 = smu_1x8.recorded_commands();
        let expected_c4_arg = encode_core_margin_arg(0, 0, 4, -15);
        assert!(
            cmds_1x8.iter().any(|(mb, op, args)| *mb == Mailbox::Rsmu
                && *op == cmd::RSMU_SET_DLDO_PSM_MARGIN
                && args[0] == expected_c4_arg),
            "expected core 4 on 1x8 to encode ccd=0, core=4, got {:?}",
            cmds_1x8
        );

        // 2. 2x8 (7950X) with SMT siblings and kernel-style CCD1 core_ids 8..=15
        let root_2x8 = unique_temp_dir("topo_2x8_smt");
        let smu_2x8 = populate_fake_sysfs_with_ccd_layout(
            &root_2x8,
            &[&[0, 1, 2, 3, 4, 5, 6, 7], &[8, 9, 10, 11, 12, 13, 14, 15]],
            true,
            CODENAME_RAPHAEL,
        );
        assert_eq!(smu_2x8.num_cores(), 16);
        let verified_2x8 = smu_2x8.verify().unwrap();
        assert_eq!(verified_2x8.set_core_co_margin(12, -20).unwrap(), -20);
        let cmds_2x8 = smu_2x8.recorded_commands();
        let expected_c12_arg = encode_core_margin_arg(1, 0, 4, -20);
        assert!(
            cmds_2x8.iter().any(|(mb, op, args)| *mb == Mailbox::Rsmu
                && *op == cmd::RSMU_SET_DLDO_PSM_MARGIN
                && args[0] == expected_c12_arg),
            "expected core 12 on 2x8 to encode ccd=1, core=4 (0x{:08X}), got {:?}",
            expected_c12_arg,
            cmds_2x8
        );

        // 3. 1x6 (7600X) with physical gap [0, 1, 2, 4, 5, 6]: per-core CO refused, all-core CO allowed
        let root_1x6 = unique_temp_dir("topo_1x6_smt");
        let smu_1x6 = populate_fake_sysfs_with_ccd_layout(
            &root_1x6,
            &[&[0, 1, 2, 4, 5, 6]],
            true,
            CODENAME_RAPHAEL,
        );
        assert_eq!(smu_1x6.num_cores(), 6);
        let verified_1x6 = smu_1x6.verify().unwrap();
        let err_1x6 = verified_1x6.set_core_co_margin(0, -10).unwrap_err();
        assert!(
            err_1x6.contains("Refusing per-core Curve Optimizer"),
            "expected topology guard refusal on 1x6, got: {}",
            err_1x6
        );
        let all_res_1x6 = verified_1x6.set_all_core_co_margin(-10).unwrap();
        assert_eq!(all_res_1x6, vec![-10; 6]);

        // 4. 2x6 (12-core 7900X: kernel-style core_ids 0..=5 on CCD 0 and 8..=13 on CCD 1):
        // per-core CO and short uniform core_offsets must be refused, while all_core_offset / full-length uniform CO succeeds!
        let root_2x6 = unique_temp_dir("topo_2x6_smt");
        let smu_2x6 = populate_fake_sysfs_with_ccd_layout(
            &root_2x6,
            &[&[0, 1, 2, 3, 4, 5], &[8, 9, 10, 11, 12, 13]],
            true,
            CODENAME_RAPHAEL,
        );
        assert_eq!(smu_2x6.num_cores(), 12);
        let verified_2x6 = smu_2x6.verify().unwrap();
        let err_2x6 = verified_2x6.set_core_co_margin(8, -12).unwrap_err();
        assert!(
            err_2x6.contains("Refusing per-core Curve Optimizer"),
            "expected topology guard refusal on 2x6 (7900X), got: {}",
            err_2x6
        );
        let all_res_2x6 = verified_2x6.set_all_core_co_margin(-12).unwrap();
        assert_eq!(all_res_2x6, vec![-12; 12]);

        // Short uniform array (e.g. [-25] or [-20, -20]) on 2x6 must be refused at topology validation
        // and apply time so it never widens to all 12 cores!
        let mut short_uniform = CpuAdjustConfig::default();
        short_uniform.core_offsets = vec![-25];
        let short_err = validate_config_topology(&short_uniform, &smu_2x6.cpu_dir).unwrap_err();
        assert!(
            short_err.contains("length must equal the physical core count (12)"),
            "got: {}",
            short_err
        );
        smu_2x6.clear_recorded_commands();
        let short_apply = apply_config(&smu_2x6, &short_uniform);
        assert!(!short_apply.is_ok());
        assert!(
            smu_2x6.recorded_commands().is_empty(),
            "short uniform core_offsets on 2x6 must not send any SMU commands"
        );
    }

    #[test]
    fn test_none_limits_are_not_sent_and_default_config_produces_zero_sysfs_or_smu_writes() {
        let root = unique_temp_dir("noop_apply");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);

        let before_files = snapshot_dir_files(&root);
        let default_cfg = CpuAdjustConfig::default();
        let res = apply_config(&smu, &default_cfg);
        assert!(res.is_ok(), "errors: {:?}", res.errors);
        assert!(
            smu.recorded_commands().is_empty(),
            "default config must not send any SMU commands, sent: {:?}",
            smu.recorded_commands()
        );
        let after_files = snapshot_dir_files(&root);
        assert_eq!(
            before_files, after_files,
            "default config must produce zero sysfs writes"
        );

        // Setting only tctl_max_c = Some(88) with PPT/TDC/EDC = None must ONLY send RSMU_SET_TCTL_MAX / MP1_SET_TCTL_MAX
        let before_devices = snapshot_dir_files(&root.join("sys/devices"));
        let before_class = snapshot_dir_files(&root.join("sys/class"));
        let mut cfg = CpuAdjustConfig::default();
        cfg.tctl_max_c = Some(88);
        let res2 = apply_config(&smu, &cfg);
        assert!(res2.is_ok(), "errors: {:?}", res2.errors);
        let cmds = smu.recorded_commands();
        assert!(cmds.iter().any(|(_, op, _)| *op == cmd::RSMU_SET_TCTL_MAX));
        assert!(!cmds
            .iter()
            .any(|(_, op, _)| *op == cmd::RSMU_SET_PPT_FAST_LIMIT));
        assert!(!cmds
            .iter()
            .any(|(_, op, _)| *op == cmd::RSMU_SET_TDC_VDD_LIMIT));
        assert!(!cmds
            .iter()
            .any(|(_, op, _)| *op == cmd::RSMU_SET_EDC_VDD_LIMIT));
        assert_eq!(
            before_devices,
            snapshot_dir_files(&root.join("sys/devices")),
            "setting only tctl_max_c must not modify any sys/devices files"
        );
        assert_eq!(
            before_class,
            snapshot_dir_files(&root.join("sys/class")),
            "setting only tctl_max_c must not modify any sys/class files"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_epp_vs_governor_refusal_and_multi_policy_precheck() {
        let root = unique_temp_dir("epp_refusal");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);

        // Create a second policy directory (policy1) whose scaling_governor is "performance",
        // while policy0 has scaling_governor = "powersave".
        let pol1 = smu.cpu_dir.join("cpufreq/policy1");
        fs::create_dir_all(&pol1).unwrap();
        fs::write(pol1.join("scaling_governor"), "performance\n").unwrap();
        fs::write(pol1.join("energy_performance_preference"), "performance\n").unwrap();

        // Attempting to set EPP to "balance_power" must fail BEFORE writing policy0!
        let err = set_amd_pstate_epp_at(&smu.cpu_dir, "balance_power").unwrap_err();
        assert!(
            err.contains("scaling_governor is 'performance'"),
            "expected governor conflict error, got: {}",
            err
        );
        let pol0_epp = fs::read_to_string(
            smu.cpu_dir
                .join("cpufreq/policy0/energy_performance_preference"),
        )
        .unwrap();
        let pol1_gov = fs::read_to_string(pol1.join("scaling_governor")).unwrap();
        assert_eq!(
            pol0_epp.trim(),
            "balance_performance",
            "policy0 must remain untouched when policy1 pre-check fails"
        );
        assert_eq!(
            pol1_gov.trim(),
            "performance",
            "set_amd_pstate_epp_at must never silently overwrite scaling_governor"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_best_effort_apply_collects_multiple_errors_and_orders_governor_before_epp() {
        let root = unique_temp_dir("best_effort");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);

        // Set initial governor in fake sysfs to "performance"
        fs::write(
            smu.cpu_dir.join("cpufreq/policy0/scaling_governor"),
            "performance\n",
        )
        .unwrap();

        // Inject failures on PPT limit and PBO scalar, while keeping governor + EPP valid
        smu.fail_smu_command(cmd::RSMU_SET_PPT_FAST_LIMIT);
        smu.fail_smu_command(cmd::RSMU_SET_FIT_LIMIT_SCALAR);

        let mut cfg = CpuAdjustConfig::default();
        cfg.ppt_limit_w = Some(120);
        cfg.tctl_max_c = Some(85);
        cfg.pbo_scalar = Some(3);
        cfg.pstate_governor = Some("powersave".to_string());
        cfg.pstate_epp = Some("balance_power".to_string());
        cfg.igpu_dpm_level = Some("low".to_string());

        let res = apply_config(&smu, &cfg);
        assert_eq!(
            res.errors.len(),
            2,
            "expected 2 SMU errors collected, got: {:?}",
            res.errors
        );
        assert!(res.errors.iter().any(|e| e.contains("ppt_limit_w")));
        assert!(res.errors.iter().any(|e| e.contains("pbo_scalar")));

        // Verify governor was updated to powersave BEFORE EPP was set to balance_power, and iGPU DPM was still applied
        let gov = fs::read_to_string(smu.cpu_dir.join("cpufreq/policy0/scaling_governor")).unwrap();
        let epp = fs::read_to_string(
            smu.cpu_dir
                .join("cpufreq/policy0/energy_performance_preference"),
        )
        .unwrap();
        let dpm = fs::read_to_string(
            smu.drm_dir
                .join("card1/device/power_dpm_force_performance_level"),
        )
        .unwrap();
        assert_eq!(gov.trim(), "powersave");
        assert_eq!(epp.trim(), "balance_power");
        assert_eq!(dpm.trim(), "low");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_encode_decode_core_margin() {
        let encoded = encode_core_margin_arg(0, 0, 0, -10);
        assert_eq!(encoded, 0x0000_FFF6);
        assert_eq!(decode_core_margin(encoded), -10);

        let encoded_c4 = encode_core_margin_arg(0, 0, 4, -15);
        assert_eq!(encoded_c4, 0x0040_FFF1);
        assert_eq!(decode_core_margin(encoded_c4), -15);

        let encoded_c7 = encode_core_margin_arg(0, 0, 7, -20);
        assert_eq!(encoded_c7, 0x0070_FFEC);
        assert_eq!(decode_core_margin(encoded_c7), -20);

        let encoded_zero = encode_core_margin_arg(0, 0, 1, 0);
        assert_eq!(encoded_zero, 0x0010_0000);
        assert_eq!(decode_core_margin(encoded_zero), 0);
    }

    #[test]
    fn test_encode_all_core_margin() {
        assert_eq!(encode_all_core_margin_arg(-10), 0x0000_FFF6);
        assert_eq!(encode_all_core_margin_arg(-20), 0x0000_FFEC);
        assert_eq!(encode_all_core_margin_arg(0), 0x0000_0000);
    }

    #[test]
    fn test_parse_pm_table_bytes() {
        let mut fake = vec![0u8; 1704];
        let mut set_f32 = |idx: usize, val: f32| {
            fake[idx * 4..(idx + 1) * 4].copy_from_slice(&val.to_le_bytes());
        };
        set_f32(2, 142.0);
        set_f32(3, 62.5);
        set_f32(8, 110.0);
        set_f32(9, 41.0);
        set_f32(10, 90.0);
        set_f32(11, 68.25);
        set_f32(61, 170.0);
        set_f32(62, 58.5);
        set_f32(70, 2000.0);
        set_f32(293, 4.5);
        set_f32(309, 55.0);

        let parsed = parse_pm_table_bytes(PM_TABLE_VERSION_RAPHAEL, &fake).unwrap();
        assert_eq!(parsed.ppt_limit_w, 142.0);
        assert_eq!(parsed.ppt_value_w, 62.5);
        assert_eq!(parsed.tdc_limit_a, 110.0);
        assert_eq!(parsed.tdc_value_a, 41.0);
        assert_eq!(parsed.tctl_limit_c, 90.0);
        assert_eq!(parsed.tctl_value_c, 68.25);
        assert_eq!(parsed.edc_limit_a, 170.0);
        assert_eq!(parsed.edc_value_a, 58.5);
        assert_eq!(parsed.fclk_mhz, 2000.0);
        assert_eq!(parsed.core_power_w[0], 4.5);
        assert_eq!(parsed.core_temp_c[0], 55.0);

        assert!(parse_pm_table_bytes(PM_TABLE_VERSION_RAPHAEL, &[0u8; 64]).is_err());

        // Granite Ridge 1-CCD (0x00620105): 8 core slots at core_base=301, EDC at 63/64, FCLK/UCLK/MCLK at 71/75/79
        let mut gr1 = vec![0u8; 0x724];
        let mut set_gr1 = |idx: usize, val: f32| {
            gr1[idx * 4..(idx + 1) * 4].copy_from_slice(&val.to_le_bytes());
        };
        set_gr1(2, 88.0);
        set_gr1(8, 75.0);
        set_gr1(10, 95.0);
        set_gr1(63, 150.0);
        set_gr1(64, 48.0);
        set_gr1(71, 2000.0);
        set_gr1(75, 3000.0);
        set_gr1(79, 3000.0);
        set_gr1(301, 5.2); // core 0 power
        set_gr1(309, 1.15); // core 0 voltage
        set_gr1(317, 52.0); // core 0 temp
        set_gr1(325, 5.45); // core 0 clk
        let parsed_gr1 = parse_pm_table_bytes(PM_TABLE_VERSION_GRANITE_RIDGE_1CCD, &gr1).unwrap();
        assert_eq!(parsed_gr1.pm_version, PM_TABLE_VERSION_GRANITE_RIDGE_1CCD);
        assert_eq!(parsed_gr1.edc_limit_a, 150.0);
        assert_eq!(parsed_gr1.edc_value_a, 48.0);
        assert_eq!(parsed_gr1.fclk_mhz, 2000.0);
        assert_eq!(parsed_gr1.uclk_mhz, 3000.0);
        assert_eq!(parsed_gr1.mclk_mhz, 3000.0);
        assert_eq!(parsed_gr1.core_power_w[0], 5.2);
        assert_eq!(parsed_gr1.core_voltage_v[0], 1.15);
        assert_eq!(parsed_gr1.core_temp_c[0], 52.0);
        assert_eq!(parsed_gr1.core_clk_ghz[0], 5.45);

        // Granite Ridge 2-CCD (0x00620205) with 12 active cores (4 fused-off slots at indices 2,3,12,13)
        let mut gr2 = vec![0u8; 0x994];
        let mut set_gr2 = |idx: usize, val: f32| {
            gr2[idx * 4..(idx + 1) * 4].copy_from_slice(&val.to_le_bytes());
        };
        set_gr2(2, 162.0);
        set_gr2(8, 120.0);
        set_gr2(10, 95.0);
        set_gr2(63, 180.0);
        set_gr2(64, 92.5);
        set_gr2(71, 2000.0);
        set_gr2(75, 3000.0);
        set_gr2(79, 3000.0);
        let active_slots = [0usize, 1, 4, 5, 6, 7, 8, 9, 10, 11, 14, 15];
        for (logical, &slot) in active_slots.iter().enumerate() {
            set_gr2(301 + slot, 3.0 + logical as f32 * 0.1);
            set_gr2(301 + 16 + slot, 1.10 + logical as f32 * 0.01);
            set_gr2(301 + 32 + slot, 40.0 + logical as f32);
            set_gr2(301 + 48 + slot, 5.0 + logical as f32 * 0.05);
            set_gr2(301 + 64 + slot, 4.8 + logical as f32 * 0.05);
            set_gr2(301 + 80 + slot, 80.0);
        }
        // Fused-off slots may still carry ambient temp values while power/voltage/clk are 0.0
        for &fused in &[2usize, 3, 12, 13] {
            set_gr2(301 + 32 + fused, 33.0);
        }
        let parsed_gr2 = parse_pm_table_bytes(PM_TABLE_VERSION_GRANITE_RIDGE_2CCD, &gr2).unwrap();
        assert_eq!(parsed_gr2.pm_version, PM_TABLE_VERSION_GRANITE_RIDGE_2CCD);
        assert_eq!(parsed_gr2.edc_limit_a, 180.0);
        assert_eq!(parsed_gr2.edc_value_a, 92.5);
        assert_eq!(parsed_gr2.fclk_mhz, 2000.0);
        assert_eq!(parsed_gr2.uclk_mhz, 3000.0);
        assert_eq!(parsed_gr2.mclk_mhz, 3000.0);
        // Active cores 0..11 compacted sequentially; slots 12..15 zeroed
        for logical in 0..12 {
            assert!((parsed_gr2.core_power_w[logical] - (3.0 + logical as f32 * 0.1)).abs() < 1e-4);
            assert!((parsed_gr2.core_temp_c[logical] - (40.0 + logical as f32)).abs() < 1e-4);
            assert!(
                (parsed_gr2.core_clk_ghz[logical] - (5.0 + logical as f32 * 0.05)).abs() < 1e-4
            );
        }
        for empty in 12..16 {
            assert_eq!(parsed_gr2.core_power_w[empty], 0.0);
            assert_eq!(parsed_gr2.core_voltage_v[empty], 0.0);
            assert_eq!(parsed_gr2.core_temp_c[empty], 0.0);
        }
        assert!(parse_pm_table_bytes(PM_TABLE_VERSION_GRANITE_RIDGE_2CCD, &[0u8; 1000]).is_err());
    }

    #[test]
    fn test_effective_core_offset_all_shapes_and_daemon_lock_inode_recheck() {
        // Round 4 Fix 1 (#3, #5, #14) & Fix 4 (#1, #12):
        // Verify apply_config over fake SMU for:
        // 1. all-core only
        // 2. all-core plus sparse
        // 3. all-core plus a short dense array
        // 4. dense only (short array leaves remaining cores untouched)
        // 5. sparse only (leaves unconfigured cores untouched)
        // 6. owner's legacy config (`core_offsets = [...]` + duplicate `core_0..core_7`)
        // 7. 2x6 (6-core-per-CCD) with `all_core_offset` + uniform `core_offsets`
        // 8. `acquire_daemon_lock` and `verify_still_linked` across lock-file unlink
        let root = unique_temp_dir("co_shapes_and_lock");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);

        let assert_smu_matches_effective = |cfg: &CpuAdjustConfig| {
            let res = apply_config(&smu, cfg);
            assert!(res.is_ok(), "apply_config failed: {:?}", res.errors);
            let verified = smu.verify().unwrap();
            let live = verified.get_all_core_co_margins().unwrap();
            for core_id in 0..8 {
                if let Some(exp) = cfg.effective_core_offset(core_id) {
                    assert_eq!(
                        live[core_id], exp,
                        "core {} live CO {} != effective {}",
                        core_id, live[core_id], exp
                    );
                }
            }
            live
        };

        // 1. All-core only
        let mut cfg_all = CpuAdjustConfig::default();
        cfg_all.all_core_offset = Some(-12);
        let live = assert_smu_matches_effective(&cfg_all);
        assert_eq!(live, vec![-12; 8]);

        // 2. All-core plus sparse override
        let mut cfg_all_sparse = CpuAdjustConfig::default();
        cfg_all_sparse.all_core_offset = Some(-25);
        cfg_all_sparse.sparse_core_offsets.insert(3, -5);
        let live = assert_smu_matches_effective(&cfg_all_sparse);
        assert_eq!(live, vec![-25, -25, -25, -5, -25, -25, -25, -25]);

        // 3. All-core plus a short dense array (#3, #5, #14)
        let mut cfg_all_short_dense = CpuAdjustConfig::default();
        cfg_all_short_dense.all_core_offset = Some(-15);
        cfg_all_short_dense.core_offsets = vec![-5, -8];
        let live = assert_smu_matches_effective(&cfg_all_short_dense);
        assert_eq!(live, vec![-5, -8, -15, -15, -15, -15, -15, -15]);

        // 4. Dense only (reset hardware to 0 first so we can verify cores 2..7 stay untouched at 0)
        let mut cfg_zero = CpuAdjustConfig::default();
        cfg_zero.all_core_offset = Some(0);
        assert_smu_matches_effective(&cfg_zero);

        let mut cfg_dense_only = CpuAdjustConfig::default();
        cfg_dense_only.core_offsets = vec![-10, -14];
        let live = assert_smu_matches_effective(&cfg_dense_only);
        assert_eq!(live, vec![-10, -14, 0, 0, 0, 0, 0, 0]);

        // 5. Sparse only (reset hardware to 0 first)
        assert_smu_matches_effective(&cfg_zero);
        let mut cfg_sparse_only = CpuAdjustConfig::default();
        cfg_sparse_only.sparse_core_offsets.insert(1, -18);
        cfg_sparse_only.sparse_core_offsets.insert(6, -22);
        let live = assert_smu_matches_effective(&cfg_sparse_only);
        assert_eq!(live, vec![0, -18, 0, 0, 0, 0, -22, 0]);

        // 6. Owner's legacy config (`core_offsets = [...]` + duplicate `core_0..core_7`)
        let legacy_toml = "\
tctl_max_c = 85
ppt_limit_w = 142
tdc_limit_a = 110
edc_limit_a = 170
core_offsets = [-17, -23, -23, -23, -12, -23, -12, -23]

[curve_optimizer]
core_0 = -17
core_1 = -23
core_2 = -23
core_3 = -23
core_4 = -12
core_5 = -23
core_6 = -12
core_7 = -23
";
        let (legacy_cfg, warnings) =
            CpuAdjustConfig::parse_toml_with_warnings(legacy_toml).unwrap();
        assert!(!warnings.is_empty());
        let expected_legacy = vec![-17, -23, -23, -23, -12, -23, -12, -23];
        for (i, &exp) in expected_legacy.iter().enumerate() {
            assert_eq!(legacy_cfg.effective_core_offset(i), Some(exp));
        }
        let live = assert_smu_matches_effective(&legacy_cfg);
        assert_eq!(live, expected_legacy);

        // 7. 2x6 (12-core partially fused CCD) with all_core_offset = -20 and core_offsets = [-10; 12]
        let root_2x6 = unique_temp_dir("co_shapes_2x6");
        let smu_2x6 = populate_fake_sysfs(&root_2x6, 12, CODENAME_RAPHAEL);
        let mut cfg_2x6 = CpuAdjustConfig::default();
        cfg_2x6.all_core_offset = Some(-20);
        cfg_2x6.core_offsets = vec![-10; 12];
        assert_eq!(cfg_2x6.uniform_effective_core_offset(12), Ok(Some(-10)));
        let res_2x6 = apply_config(&smu_2x6, &cfg_2x6);
        assert!(res_2x6.is_ok(), "2x6 apply failed: {:?}", res_2x6.errors);
        assert_eq!(res_2x6.readback_margins, Some(vec![-10; 12]));

        // 8. Daemon lock inode verification (`verify_still_linked`) when lock file is unlinked (#1, #12)
        let lock_guard = smu
            .acquire_daemon_lock()
            .expect("first lock should succeed");
        assert!(lock_guard.verify_still_linked());
        assert!(
            smu.acquire_daemon_lock().is_err(),
            "second lock while held must fail"
        );
        // Simulate systemd RuntimeDirectory deletion unlinking daemon.lock while held
        fs::remove_file(&smu.daemon_lock_path).unwrap();
        assert!(
            !lock_guard.verify_still_linked(),
            "verify_still_linked must detect unlinked lock path"
        );
        drop(lock_guard);
        let reacquired = smu
            .acquire_daemon_lock()
            .expect("re-acquiring after unlink + drop should succeed");
        assert!(reacquired.verify_still_linked());
    }

    #[test]
    fn test_no_aggressive_interim_co_and_failed_per_core_write_safety() {
        // Round 5 Fix 2 (finding #4):
        // On a per-core-capable part with `all_core_offset = -28` and `core_3 = -10`:
        // 1. `apply_config` must NOT send `SetAllDldoPsmMargin` (0x07 / 0x36) first; it must write
        //    each core's effective value directly with `SetDldoPsmMargin` (0x06).
        // 2. If the `0x06` write for core 3 fails, core 3 must stay at its old value (0), never at
        //    the more aggressive -28 all-core value.
        use crate::smu::cmd::{
            MP1_SET_ALL_DLDO_PSM_MARGIN, RSMU_SET_ALL_DLDO_PSM_MARGIN, RSMU_SET_DLDO_PSM_MARGIN,
        };

        let root = unique_temp_dir("no_interim_co");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);

        let mut cfg = CpuAdjustConfig::default();
        cfg.all_core_offset = Some(-28);
        cfg.sparse_core_offsets.insert(3, -10);

        // Inject a failure on core 3's per-core write (0x06)
        smu.set_fail_06_target(0, 3, true);
        smu.clear_recorded_commands();
        let res = apply_config(&smu, &cfg);
        assert!(
            !res.is_ok() && res.errors.iter().any(|e| e.starts_with("core_3:")),
            "expected core_3 write failure, got: {:?}",
            res.errors
        );

        let cmds = smu.recorded_commands();
        assert!(
            !cmds.iter().any(|(_, op, _)| {
                *op == RSMU_SET_ALL_DLDO_PSM_MARGIN || *op == MP1_SET_ALL_DLDO_PSM_MARGIN
            }),
            "must NEVER send SetAllDldoPsmMargin when per-core values differ, got: {:?}",
            cmds
        );
        assert!(
            cmds.iter()
                .any(|(_, op, _)| *op == RSMU_SET_DLDO_PSM_MARGIN),
            "expected per-core RSMU_SET_DLDO_PSM_MARGIN (0x06) commands"
        );

        let live_after_fail = smu.verify().unwrap().get_all_core_co_margins().unwrap();
        assert_eq!(
            live_after_fail[3], 0,
            "core 3 must remain at 0 (never exposed to -28) when its per-core 0x06 write fails"
        );
        for c in [0, 1, 2, 4, 5, 6, 7] {
            assert_eq!(live_after_fail[c], -28);
        }

        // Clear the failure and retry -> core 3 now converges to -10
        smu.set_fail_06_target(0, 3, false);
        let res_ok = apply_config(&smu, &cfg);
        assert!(res_ok.is_ok(), "retry failed: {:?}", res_ok.errors);
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![-28, -28, -28, -10, -28, -28, -28, -28]
        );
    }

    #[test]
    fn test_liveness_lock_daemon_waits_for_direct_apply_and_exits_only_for_daemon() {
        // Round 5 Fix 3 (finding #3):
        // When a short-lived root `direct-apply` holds `daemon.lock` while the daemon starts,
        // `acquire_daemon_lock` waits and acquires the lock once `direct-apply` releases it,
        // instead of exiting with EXIT_CODE_ALREADY_RUNNING (75).
        let root = unique_temp_dir("liveness_wait_direct_apply");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);

        let direct_guard = match smu.acquire_direct_apply_lock() {
            DirectApplyLockOutcome::Acquired(g) => g,
            other => panic!("expected Acquired for direct-apply lock, got {:?}", other),
        };

        let smu_for_release = smu.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(90));
            // Simulate a root CLI/GUI saving and applying while the daemon is waiting on startup
            let mut cfg = CpuAdjustConfig::default();
            cfg.all_core_offset = Some(-14);
            let res = apply_config(&smu_for_release, &cfg);
            assert!(res.is_ok());
            drop(direct_guard);
        });

        // Daemon startup waits for direct-apply to release the lock and then acquires it
        let daemon_guard = smu
            .acquire_daemon_lock()
            .expect("daemon must wait for direct-apply holder and acquire lock");
        releaser.join().unwrap();
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![-14; 8]
        );

        // While the daemon holds the lock, a second daemon fails immediately with "already running"
        let second_daemon_err = smu.acquire_daemon_lock().unwrap_err();
        assert!(
            second_daemon_err.contains("already running"),
            "got: {}",
            second_daemon_err
        );

        // And a root direct-apply sees `DaemonRunning` immediately
        assert!(matches!(
            smu.acquire_direct_apply_lock(),
            DirectApplyLockOutcome::DaemonRunning
        ));

        drop(daemon_guard);
    }
}
