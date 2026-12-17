use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_CONFIG_PATH: &str = "/etc/cpu-adjust/config.toml";
pub const MAX_CONFIG_BYTES: u64 = 64 * 1024;

#[cfg(unix)]
pub const O_NOFOLLOW: i32 = 0o400000;
#[cfg(unix)]
pub const O_NONBLOCK: i32 = 0o4000;
#[cfg(unix)]
pub const ELOOP: i32 = 40;
#[cfg(unix)]
pub const S_IFMT: u32 = 0o170000;
#[cfg(unix)]
pub const S_IFREG: u32 = 0o100000;

#[cfg(unix)]
const LOCK_SH: i32 = 1;
#[cfg(unix)]
const LOCK_EX: i32 = 2;
#[cfg(unix)]
const LOCK_NB: i32 = 4;
#[cfg(unix)]
const LOCK_UN: i32 = 8;

#[cfg(unix)]
extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
    fn getuid() -> u32;
    fn geteuid() -> u32;
    fn fchmod(fd: i32, mode: u32) -> i32;
    fn fchown(fd: i32, owner: u32, group: u32) -> i32;
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLoadError {
    /// Lock contention, EINTR/EAGAIN, mid-write fstat change, or 0-byte incomplete write.
    /// Daemon must NOT consume/advance `last_disk_mtime` and must NOT set `config_parse_error = true`.
    Transient(String),
    /// Missing file, symlink, FIFO/non-regular file, permission denied, or >64 KiB file.
    InvalidFile(String),
    /// Syntax error or range/constraint validation failure in the TOML content.
    ParseOrValidate(String),
}

impl ConfigLoadError {
    pub fn message(&self) -> &str {
        match self {
            Self::Transient(s) | Self::InvalidFile(s) | Self::ParseOrValidate(s) => s,
        }
    }
}

#[cfg(unix)]
pub fn lookup_group_gid_from(group_path: &Path, group_name: &str) -> Option<u32> {
    let content = fs::read_to_string(group_path).ok()?;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split(':');
        let name = parts.next()?;
        let _passwd = parts.next()?;
        let gid_str = parts.next()?;
        if name == group_name {
            if let Ok(gid) = gid_str.parse::<u32>() {
                return Some(gid);
            }
        }
    }
    None
}

/// Returns an actionable permission hint message when a configuration write fails with PermissionDenied.
pub fn config_permission_hint(path: &Path) -> String {
    config_permission_hint_from(
        path,
        Path::new("/etc/group"),
        Path::new("/etc/passwd"),
        Path::new("/proc/self/status"),
    )
}

/// Injectable variant of [`config_permission_hint`] that reads group, passwd, and process status
/// from custom paths for unit testing, looking up the current process UID via `getuid()`.
pub fn config_permission_hint_from(
    path: &Path,
    group_path: &Path,
    passwd_path: &Path,
    status_path: &Path,
) -> String {
    #[cfg(unix)]
    let uid = unsafe { getuid() };
    #[cfg(not(unix))]
    let uid = 1000;
    config_permission_hint_with_uid(path, group_path, passwd_path, status_path, uid)
}

/// Core implementation of [`config_permission_hint`] with explicit `uid`.
///
/// Chooses one of four messages:
/// 1. The group doesn't exist:
///    `"Permission denied writing <path>. Run: sudo ./scripts/install.sh"`
/// 2. The user isn't a member (not in the member list and primary gid != group gid):
///    `"Permission denied writing <path>. Add yourself: sudo usermod -aG cpu-adjust <user>, then log out and back in."`
/// 3. The user is a member in /etc/group but the process doesn't have the gid:
///    `"You're in the 'cpu-adjust' group, but this session started before you were added. Log out and back in (or restart the app with: sg cpu-adjust -c 'cpu-adjust gui')."`
/// 4. The process does have the gid:
///    `"Permission denied writing <path>: check the file is root:cpu-adjust mode 0660 (re-run sudo ./scripts/install.sh)."`
pub fn config_permission_hint_with_uid(
    path: &Path,
    group_path: &Path,
    passwd_path: &Path,
    status_path: &Path,
    uid: u32,
) -> String {
    let group_data = fs::read_to_string(group_path).ok();
    let group_info: Option<(u32, Vec<String>)> = group_data.and_then(|content| {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split(':');
            let name = parts.next()?.trim();
            if name == "cpu-adjust" {
                let _pw = parts.next()?;
                let gid_str = parts.next()?;
                let gid = gid_str.trim().parse::<u32>().ok()?;
                let members_str = parts.next().unwrap_or("");
                let members: Vec<String> = members_str
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                return Some((gid, members));
            }
        }
        None
    });

    let (group_gid, members) = match group_info {
        Some(info) => info,
        None => {
            // Case 1: The group doesn't exist
            return format!(
                "Permission denied writing {}. Run: sudo ./scripts/install.sh",
                path.display()
            );
        }
    };

    let status_data = fs::read_to_string(status_path).ok();
    let mut process_gids = BTreeSet::new();
    if let Some(ref content) = status_data {
        for line in content.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("Gid:") {
                for token in rest.split_whitespace() {
                    if let Ok(gid) = token.parse::<u32>() {
                        process_gids.insert(gid);
                    }
                }
            } else if let Some(rest) = line.strip_prefix("Groups:") {
                for token in rest.split_whitespace() {
                    if let Ok(gid) = token.parse::<u32>() {
                        process_gids.insert(gid);
                    }
                }
            }
        }
    }

    if process_gids.contains(&group_gid) {
        // Case 4: The process does have the gid
        return format!(
            "Permission denied writing {}: check the file is root:cpu-adjust mode 0660 (re-run sudo ./scripts/install.sh).",
            path.display()
        );
    }

    let passwd_data = fs::read_to_string(passwd_path).ok();
    let user_info: Option<(String, u32)> = passwd_data.and_then(|content| {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split(':');
            let user = parts.next()?.trim().to_string();
            let _pw = parts.next()?;
            let uid_str = parts.next()?;
            let line_uid = uid_str.trim().parse::<u32>().ok()?;
            if line_uid == uid {
                let gid_str = parts.next()?;
                let primary_gid = gid_str.trim().parse::<u32>().ok()?;
                return Some((user, primary_gid));
            }
        }
        None
    });

    let (username, primary_gid) = match user_info {
        Some((u, g)) => (u, g),
        None => (
            std::env::var("USER").unwrap_or_else(|_| "$USER".to_string()),
            u32::MAX,
        ),
    };

    let is_member = members.iter().any(|m| m == &username) || primary_gid == group_gid;
    if is_member {
        // Case 3: The user is a member in /etc/group but the process doesn't have the gid
        "You're in the 'cpu-adjust' group, but this session started before you were added. Log out and back in (or restart the app with: sg cpu-adjust -c 'cpu-adjust gui').".to_string()
    } else {
        // Case 2: The user isn't a member (not in the member list and primary gid != group gid)
        format!(
            "Permission denied writing {}. Add yourself: sudo usermod -aG cpu-adjust {}, then log out and back in.",
            path.display(),
            username
        )
    }
}

/// Formats the permission hint for the GUI bottom status banner.
/// In case 3 (session started before user was added), ensures the key instruction
/// "Log out and back in" appears first so it remains visible even if the banner truncates.
pub fn gui_permission_banner_from_hint(hint: &str) -> String {
    if hint.contains("this session started before you were added") {
        "Log out and back in (or restart the app with: sg cpu-adjust -c 'cpu-adjust gui'). You're in the 'cpu-adjust' group, but this session started before you were added.".to_string()
    } else {
        hint.to_string()
    }
}

#[cfg(unix)]
struct FlockGuard {
    fd: i32,
}

#[cfg(unix)]
impl FlockGuard {
    /// Opportunistic non-blocking shared lock for the daemon reader: tries up to 3 quick attempts
    /// (~4 ms max) and returns `None` if another process holds an exclusive lock, so an untrusted
    /// or slow lock holder can never DoS the daemon reader.
    fn try_acquire_shared_opportunistic(fd: i32) -> Option<Self> {
        for attempt in 0..3 {
            let rc = unsafe { flock(fd, LOCK_SH | LOCK_NB) };
            if rc == 0 {
                return Some(Self { fd });
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        None
    }

    fn acquire_exclusive(fd: i32) -> Result<Self, String> {
        for attempt in 0..200 {
            let rc = unsafe { flock(fd, LOCK_EX | LOCK_NB) };
            if rc == 0 {
                return Ok(Self { fd });
            }
            if attempt < 199 {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Err("Timed out acquiring exclusive flock on configuration file".to_string())
    }
}

#[cfg(unix)]
impl Drop for FlockGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = flock(self.fd, LOCK_UN);
        }
    }
}

pub const VALID_EPP_VALUES: &[&str] = &[
    "performance",
    "balance_performance",
    "balance_power",
    "power",
];

pub const VALID_GOVERNOR_VALUES: &[&str] = &[
    "powersave",
    "performance",
    "ondemand",
    "schedutil",
    "userspace",
    "conservative",
];

pub const VALID_IGPU_DPM_LEVELS: &[&str] = &[
    "auto",
    "low",
    "high",
    "profile_standard",
    "profile_min_sclk",
    "profile_min_mclk",
    "profile_peak",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuAdjustConfig {
    /// Detected CPU model string from `/proc/cpuinfo` that this config targets; triggers auto-reset on CPU change.
    pub cpu_model: Option<String>,
    /// Target maximum temperature limit (`TctlMax`) in °C (e.g., `Some(90)`). `None` leaves firmware default untouched.
    pub tctl_max_c: Option<u32>,
    /// Optional Package Power Tracking (PPT) limit in Watts. `None` leaves firmware default untouched.
    pub ppt_limit_w: Option<u32>,
    /// Optional Thermal Design Current (TDC) limit in Amps. `None` leaves firmware default untouched.
    pub tdc_limit_a: Option<u32>,
    /// Optional Electrical Design Current (EDC) limit in Amps. `None` leaves firmware default untouched.
    pub edc_limit_a: Option<u32>,
    /// Daemon verification poll interval in seconds.
    pub poll_interval_secs: u64,
    /// Optional uniform all-core Curve Optimizer offset (`-50..=+10`). `None` leaves all-core CO untouched.
    pub all_core_offset: Option<i16>,
    /// Dense per-core Curve Optimizer offsets for physical CPU cores `0..len`. Empty means no dense array.
    pub core_offsets: Vec<i16>,
    /// Sparse per-core Curve Optimizer overrides (`[curve_optimizer] core_N = value`), leaving unmentioned cores untouched.
    pub sparse_core_offsets: BTreeMap<usize, i16>,
    /// Optional iGPU Curve Optimizer offset (`-30..+10`).
    pub gfx_co_margin: Option<i16>,
    /// Optional SoC Rail TDC limit in Amps.
    pub tdc_soc_limit_a: Option<u32>,
    /// Optional SoC Rail EDC limit in Amps.
    pub edc_soc_limit_a: Option<u32>,
    /// Optional PBO FIT Scalar (`1..=10`).
    pub pbo_scalar: Option<u32>,
    /// Optional PROCHOT deassertion ramp time in ms (`1..=100`).
    pub prochot_ramp_ms: Option<u32>,
    /// Optional AMD P-State Energy Performance Preference (`performance`, `balance_performance`, `balance_power`, `power`).
    pub pstate_epp: Option<String>,
    /// Optional CPU scaling governor (`powersave`, `performance`, etc.).
    pub pstate_governor: Option<String>,
    /// Optional minimum CPU scaling frequency in MHz.
    pub scaling_min_freq_mhz: Option<u32>,
    /// Optional maximum CPU scaling frequency in MHz.
    pub scaling_max_freq_mhz: Option<u32>,
    /// Optional Core Performance Boost (CPB) override (`true` / `false`).
    pub cpu_boost: Option<bool>,
    /// Optional AMD P-State Dynamic EPP override (`true` / `false`).
    pub dynamic_epp: Option<bool>,
    /// Optional Raphael iGPU DPM performance level (`auto`, `low`, `high`, `profile_standard`, `profile_min_sclk`, `profile_min_mclk`, `profile_peak`).
    pub igpu_dpm_level: Option<String>,
}

impl Default for CpuAdjustConfig {
    /// Pure no-op default configuration: touches no hardware limits, no CO offsets, and no sysfs tunables.
    fn default() -> Self {
        Self {
            cpu_model: None,
            tctl_max_c: None,
            ppt_limit_w: None,
            tdc_limit_a: None,
            edc_limit_a: None,
            poll_interval_secs: 60,
            all_core_offset: None,
            core_offsets: Vec::new(),
            sparse_core_offsets: BTreeMap::new(),
            gfx_co_margin: None,
            tdc_soc_limit_a: None,
            edc_soc_limit_a: None,
            pbo_scalar: None,
            prochot_ramp_ms: None,
            pstate_epp: None,
            pstate_governor: None,
            scaling_min_freq_mhz: None,
            scaling_max_freq_mhz: None,
            cpu_boost: None,
            dynamic_epp: None,
            igpu_dpm_level: None,
        }
    }
}

fn strip_comment_outside_quotes(raw_line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in raw_line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_double || in_single) {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '#' && !in_double && !in_single {
            return &raw_line[..idx];
        }
    }
    raw_line
}

fn is_quoted(val: &str) -> bool {
    val.starts_with('"') || val.starts_with('\'') || val.ends_with('"') || val.ends_with('\'')
}

fn is_safe_key_ident(key: &str) -> bool {
    !key.is_empty() && key.len() <= 32 && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse_optional_u32(key: &str, line_num: usize, val: &str) -> Result<Option<u32>, String> {
    if is_quoted(val) {
        return Err(format!(
            "Line {}: '{}' expects an unquoted integer",
            line_num, key
        ));
    }
    if val.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let parsed = val
        .parse::<u32>()
        .map_err(|_| format!("Line {}: invalid integer value for '{}'", line_num, key))?;
    if parsed == 0 {
        Ok(None)
    } else {
        Ok(Some(parsed))
    }
}

fn parse_optional_i16(key: &str, line_num: usize, val: &str) -> Result<Option<i16>, String> {
    if is_quoted(val) {
        return Err(format!(
            "Line {}: '{}' expects an unquoted integer",
            line_num, key
        ));
    }
    if val.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let parsed = val
        .parse::<i16>()
        .map_err(|_| format!("Line {}: invalid integer value for '{}'", line_num, key))?;
    Ok(Some(parsed))
}

fn parse_optional_bool(key: &str, line_num: usize, val: &str) -> Result<Option<bool>, String> {
    if is_quoted(val) {
        return Err(format!(
            "Line {}: '{}' expects an unquoted boolean (true or false)",
            line_num, key
        ));
    }
    match val {
        "true" => Ok(Some(true)),
        "false" => Ok(Some(false)),
        "none" | "None" => Ok(None),
        _ => Err(format!(
            "Line {}: invalid boolean value for '{}' (expected true or false)",
            line_num, key
        )),
    }
}

fn parse_optional_string(key: &str, line_num: usize, val: &str) -> Result<Option<String>, String> {
    let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
        || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
    {
        &val[1..val.len() - 1]
    } else if is_quoted(val) {
        return Err(format!(
            "Line {}: mismatched quotes for '{}'",
            line_num, key
        ));
    } else {
        val
    };
    if unquoted.is_empty() || unquoted.eq_ignore_ascii_case("none") {
        Ok(None)
    } else {
        Ok(Some(unquoted.to_string()))
    }
}

/// Derives per-core Curve Optimizer offsets from CPPC preferred-core rankings:
/// highest ranking tier -> `-10` (Gold), second-highest tier -> `-12` (Silver), remaining tiers -> `-15` (Rest).
pub fn derive_cppc_tiered_offsets(rankings: &[u32]) -> Result<Vec<i16>, String> {
    if rankings.is_empty() {
        return Err("Cannot apply cppc_tiered preset: no CPU cores detected".to_string());
    }
    if rankings.len() > 16 {
        return Err(format!(
            "Cannot apply cppc_tiered preset: core count ({}) exceeds maximum 16",
            rankings.len()
        ));
    }
    if rankings.iter().all(|&r| r == 0) {
        return Err(
            "Cannot apply cppc_tiered preset: CPPC preferred-core rankings are unavailable (all 0)"
                .to_string(),
        );
    }
    let mut unique: Vec<u32> = rankings.to_vec();
    unique.sort_unstable_by(|a, b| b.cmp(a));
    unique.dedup();
    if unique.len() < 2 {
        return Err(
            "Cannot apply cppc_tiered preset: all cores report an identical CPPC ranking"
                .to_string(),
        );
    }
    let gold_rank = unique[0];
    let silver_rank = if unique.len() >= 3 {
        Some(unique[1])
    } else {
        None
    };
    let offsets = rankings
        .iter()
        .map(|&r| {
            if r == gold_rank {
                -10
            } else if Some(r) == silver_rank {
                -12
            } else {
                -15
            }
        })
        .collect();
    Ok(offsets)
}

impl CpuAdjustConfig {
    /// Returns a pure no-op default configuration stamped with `cpu_model`.
    pub fn default_for_cpu(cpu_model: &str) -> Self {
        Self {
            cpu_model: Some(cpu_model.to_string()),
            ..Self::default()
        }
    }

    /// Resets `cfg` to `CpuAdjustConfig::default_for_cpu(current_cpu)` if `cfg` belongs to a different CPU
    /// (`cpu_model` mismatch, or legacy `cpu_model == None` whose CO topology is incompatible with `cpu_dir`).
    /// Otherwise stamps `cfg.cpu_model = Some(current_cpu.to_string())`.
    pub fn reset_if_foreign_cpu(
        cfg: &mut CpuAdjustConfig,
        current_cpu: &str,
        cpu_dir: &Path,
    ) -> bool {
        if let Some(ref saved) = cfg.cpu_model {
            if saved != current_cpu {
                *cfg = CpuAdjustConfig::default_for_cpu(current_cpu);
                return true;
            }
            return false;
        }
        if cpu_dir.exists() && crate::smu::validate_config_topology(cfg, cpu_dir).is_err() {
            *cfg = CpuAdjustConfig::default_for_cpu(current_cpu);
            return true;
        }
        cfg.cpu_model = Some(current_cpu.to_string());
        false
    }

    /// Returns the effective configured Curve Optimizer offset for `core_id`, or `None` if
    /// `core_id` is untouched (BIOS default).
    /// Precedence: `sparse_core_offsets[core_id]` > `core_offsets[core_id]` > `all_core_offset`.
    pub fn effective_core_offset(&self, core_id: usize) -> Option<i16> {
        if let Some(&v) = self.sparse_core_offsets.get(&core_id) {
            Some(v)
        } else if let Some(&v) = self.core_offsets.get(core_id) {
            Some(v)
        } else {
            self.all_core_offset
        }
    }

    /// Returns `true` if any Curve Optimizer setting (`all_core_offset`, `core_offsets`, or `sparse_core_offsets`) is configured.
    pub fn has_any_co(&self) -> bool {
        self.all_core_offset.is_some()
            || !self.core_offsets.is_empty()
            || !self.sparse_core_offsets.is_empty()
    }

    /// Resolves whether every physical core `0..num_cores` shares the exact same effective
    /// Curve Optimizer offset (`effective_core_offset(i)`), as required by 6-core-per-CCD SKUs.
    /// - Returns `Ok(None)` if no CO is configured (`!self.has_any_co()` or `num_cores == 0`).
    /// - Returns `Ok(Some(margin))` if every core `0..num_cores` resolves to `Some(margin)` with the same `margin`.
    /// - Returns `Err(reason)` if cores resolve to different values or if some cores resolve to `None` while others are set.
    pub fn uniform_effective_core_offset(&self, num_cores: usize) -> Result<Option<i16>, String> {
        if !self.has_any_co() || num_cores == 0 {
            return Ok(None);
        }
        let first = self.effective_core_offset(0);
        let Some(uniform_val) = first else {
            return Err(
                "Partially fused CCD topology requires a uniform Curve Optimizer offset across all cores"
                    .to_string(),
            );
        };
        for core_id in 1..num_cores {
            if self.effective_core_offset(core_id) != Some(uniform_val) {
                return Err(
                    "Partially fused CCD topology does not support non-uniform per-core Curve Optimizer offsets"
                        .to_string(),
                );
            }
        }
        Ok(Some(uniform_val))
    }

    /// Applies staged Curve Optimizer edits from the GUI or TUI to `self` consistently:
    /// - If `co_reset_to_bios` is true, clears `all_core_offset`, `core_offsets`, and `sparse_core_offsets` first
    ///   (before applying any subsequent `all_co_dirty` or `dirty_cores` edits, fixing #9).
    /// - If `all_co_dirty` is `Some(all_val)`, sets `all_core_offset = Some(all_val)` and clears `core_offsets`
    ///   and `sparse_core_offsets` (before applying any subsequent `dirty_cores` overrides).
    /// - If any core in `dirty_cores` is being unset (`None`) while covered by `all_core_offset` or `core_offsets`,
    ///   materializes the remaining cores' effective offsets (`0..total_cores`) into `sparse_core_offsets`,
    ///   clears `all_core_offset` and `core_offsets`, and removes the unset core index (#7, #11).
    pub fn apply_staged_co_edits(
        &mut self,
        co_reset_to_bios: bool,
        all_co_dirty: Option<i16>,
        dirty_cores: &std::collections::BTreeSet<usize>,
        staged_offsets: &[Option<i16>],
    ) {
        if co_reset_to_bios {
            self.all_core_offset = None;
            self.core_offsets.clear();
            self.sparse_core_offsets.clear();
        }
        if let Some(all_val) = all_co_dirty {
            self.all_core_offset = Some(all_val.clamp(-50, 10));
            self.core_offsets.clear();
            self.sparse_core_offsets.clear();
        }

        let any_unset_needs_sparse_conversion = dirty_cores.iter().any(|&idx| {
            staged_offsets.get(idx).copied().flatten().is_none()
                && (self.all_core_offset.is_some() || idx < self.core_offsets.len())
        });
        if any_unset_needs_sparse_conversion {
            let total_cores = staged_offsets.len().max(self.core_offsets.len());
            let mut materialized = BTreeMap::new();
            for c in 0..total_cores {
                if let Some(eff) = self.effective_core_offset(c) {
                    materialized.insert(c, eff.clamp(-50, 10));
                }
            }
            for (&k, &v) in &self.sparse_core_offsets {
                materialized.insert(k, v.clamp(-50, 10));
            }
            self.all_core_offset = None;
            self.core_offsets.clear();
            self.sparse_core_offsets = materialized;
        }

        for &idx in dirty_cores {
            match staged_offsets.get(idx).copied().flatten() {
                Some(val) => {
                    let clamped = val.clamp(-50, 10);
                    if idx < self.core_offsets.len()
                        && self.sparse_core_offsets.is_empty()
                        && self.all_core_offset.is_none()
                    {
                        self.core_offsets[idx] = clamped;
                    } else {
                        self.sparse_core_offsets.insert(idx, clamped);
                    }
                }
                None => {
                    self.sparse_core_offsets.remove(&idx);
                }
            }
        }
    }

    /// Validates all fields and cross-field constraints, returning every validation error found.
    /// Never echoes raw user-supplied values into error strings; reports key names and allowed ranges only.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if let Some(ref m) = self.cpu_model {
            if m.len() > 128 || m.chars().any(|c| c.is_control()) {
                errors.push("cpu_model is invalid (max 128 non-control chars)".to_string());
            }
        }
        if let Some(v) = self.tctl_max_c {
            if !(45..=95).contains(&v) {
                errors.push("tctl_max_c is out of allowed range (45..=95 °C)".to_string());
            }
        }
        if let Some(v) = self.ppt_limit_w {
            if !(35..=230).contains(&v) {
                errors.push("ppt_limit_w is out of allowed range (35..=230 W)".to_string());
            }
        }
        if let Some(v) = self.tdc_limit_a {
            if !(20..=180).contains(&v) {
                errors.push("tdc_limit_a is out of allowed range (20..=180 A)".to_string());
            }
        }
        if let Some(v) = self.edc_limit_a {
            if !(30..=250).contains(&v) {
                errors.push("edc_limit_a is out of allowed range (30..=250 A)".to_string());
            }
        }
        if !(5..=86400).contains(&self.poll_interval_secs) {
            errors.push("poll_interval_secs is out of allowed range (5..=86400 s)".to_string());
        }
        if let Some(v) = self.all_core_offset {
            if !(-50..=10).contains(&v) {
                errors.push("all_core_offset is out of allowed range (-50..=10)".to_string());
            }
        }
        if self.core_offsets.len() > 16 {
            errors.push(
                "core_offsets exceeds maximum length (allowed: 0..=16 physical cores)".to_string(),
            );
        }
        for (idx, &offset) in self.core_offsets.iter().enumerate() {
            if !(-50..=10).contains(&offset) {
                errors.push(format!(
                    "core_offsets[{}] is out of allowed range (-50..=10)",
                    idx
                ));
            }
        }
        for (&idx, &offset) in &self.sparse_core_offsets {
            if idx >= 16 {
                errors.push(format!(
                    "core_{} index exceeds maximum core index (0..=15)",
                    idx
                ));
            }
            if !(-50..=10).contains(&offset) {
                errors.push(format!("core_{} is out of allowed range (-50..=10)", idx));
            }
        }
        if let Some(v) = self.gfx_co_margin {
            if !(-30..=10).contains(&v) {
                errors.push("gfx_co_margin is out of allowed range (-30..=10)".to_string());
            }
        }
        if let Some(v) = self.tdc_soc_limit_a {
            if !(10..=80).contains(&v) {
                errors.push("tdc_soc_limit_a is out of allowed range (10..=80 A)".to_string());
            }
        }
        if let Some(v) = self.edc_soc_limit_a {
            if !(15..=120).contains(&v) {
                errors.push("edc_soc_limit_a is out of allowed range (15..=120 A)".to_string());
            }
        }
        if let Some(v) = self.pbo_scalar {
            if !(1..=10).contains(&v) {
                errors.push("pbo_scalar is out of allowed range (1..=10)".to_string());
            }
        }
        if let Some(v) = self.prochot_ramp_ms {
            if !(1..=100).contains(&v) {
                errors.push("prochot_ramp_ms is out of allowed range (1..=100 ms)".to_string());
            }
        }
        if let Some(ref epp) = self.pstate_epp {
            if !VALID_EPP_VALUES.contains(&epp.as_str()) {
                errors.push(format!(
                    "pstate_epp is invalid (allowed: {})",
                    VALID_EPP_VALUES.join(", ")
                ));
            }
        }
        if let Some(ref gov) = self.pstate_governor {
            if !VALID_GOVERNOR_VALUES.contains(&gov.as_str()) {
                errors.push(format!(
                    "pstate_governor is invalid (allowed: {})",
                    VALID_GOVERNOR_VALUES.join(", ")
                ));
            }
        }
        if self.pstate_governor.as_deref() == Some("performance") {
            if let Some(ref epp) = self.pstate_epp {
                if epp != "performance" {
                    errors.push(
                        "pstate_epp requires pstate_governor = 'powersave' when not 'performance'"
                            .to_string(),
                    );
                }
            }
        }
        if let Some(v) = self.scaling_min_freq_mhz {
            if !(400..=6000).contains(&v) {
                errors.push(
                    "scaling_min_freq_mhz is out of allowed range (400..=6000 MHz)".to_string(),
                );
            }
        }
        if let Some(v) = self.scaling_max_freq_mhz {
            if !(400..=6000).contains(&v) {
                errors.push(
                    "scaling_max_freq_mhz is out of allowed range (400..=6000 MHz)".to_string(),
                );
            }
        }
        if let (Some(min_f), Some(max_f)) = (self.scaling_min_freq_mhz, self.scaling_max_freq_mhz) {
            if min_f > max_f {
                errors.push(
                    "scaling_min_freq_mhz cannot be greater than scaling_max_freq_mhz".to_string(),
                );
            }
        }
        if let Some(ref lvl) = self.igpu_dpm_level {
            if !VALID_IGPU_DPM_LEVELS.contains(&lvl.as_str()) {
                errors.push(format!(
                    "igpu_dpm_level is invalid (allowed: {})",
                    VALID_IGPU_DPM_LEVELS.join(", ")
                ));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Parses a TOML configuration string into `(CpuAdjustConfig, Vec<String>)` where the second
    /// element contains non-fatal warnings (such as unknown keys).
    /// Supports `all_core_offset`, dense `core_offsets = [...]`, and sparse `[curve_optimizer] core_N = value` overrides.
    /// Never echoes raw line text or values into error or warning strings.
    pub fn parse_toml_with_warnings(content: &str) -> Result<(Self, Vec<String>), String> {
        let mut cfg = Self::default();
        let mut warnings = Vec::new();
        let mut has_core_offsets_array = false;
        let mut sparse_entries: Vec<(usize, Option<i16>)> = Vec::new();

        for (line_idx, raw_line) in content.lines().enumerate() {
            let line_num = line_idx + 1;
            let line = strip_comment_outside_quotes(raw_line).trim();
            if line.is_empty() || line.starts_with('[') {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(format!("Line {}: expected 'key = value'", line_num));
            };
            let key = raw_key.trim();
            let val = raw_val.trim();

            if is_quoted(key) {
                return Err(format!(
                    "Line {}: configuration key must not be quoted",
                    line_num
                ));
            }

            match key {
                "cpu_model" => {
                    cfg.cpu_model = parse_optional_string(key, line_num, val)?;
                }
                "tctl_max_c" => {
                    cfg.tctl_max_c = parse_optional_u32(key, line_num, val)?;
                }
                "ppt_limit_w" => {
                    cfg.ppt_limit_w = parse_optional_u32(key, line_num, val)?;
                }
                "tdc_limit_a" => {
                    cfg.tdc_limit_a = parse_optional_u32(key, line_num, val)?;
                }
                "edc_limit_a" => {
                    cfg.edc_limit_a = parse_optional_u32(key, line_num, val)?;
                }
                "poll_interval_secs" => {
                    if is_quoted(val) {
                        return Err(format!(
                            "Line {}: 'poll_interval_secs' expects an unquoted integer",
                            line_num
                        ));
                    }
                    cfg.poll_interval_secs = val.parse::<u64>().map_err(|_| {
                        format!(
                            "Line {}: invalid integer value for 'poll_interval_secs'",
                            line_num
                        )
                    })?;
                }
                "all_core_offset" => {
                    cfg.all_core_offset = parse_optional_i16(key, line_num, val)?;
                }
                "core_offsets" => {
                    if is_quoted(val) {
                        return Err(format!(
                            "Line {}: 'core_offsets' expects an unquoted array '[...]'",
                            line_num
                        ));
                    }
                    let inner = val
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .ok_or_else(|| {
                            format!("Line {}: 'core_offsets' must be an array '[...]'", line_num)
                        })?;
                    let mut parsed_offsets = Vec::new();
                    if !inner.trim().is_empty() {
                        for (i, part) in inner.split(',').enumerate() {
                            let part = part.trim();
                            if part.is_empty() {
                                continue;
                            }
                            if is_quoted(part) {
                                return Err(format!(
                                    "Line {}: 'core_offsets[{}]' expects an unquoted integer",
                                    line_num, i
                                ));
                            }
                            let v = part.parse::<i16>().map_err(|_| {
                                format!(
                                    "Line {}: invalid integer value for 'core_offsets[{}]'",
                                    line_num, i
                                )
                            })?;
                            parsed_offsets.push(v);
                        }
                    }
                    cfg.core_offsets = parsed_offsets;
                    has_core_offsets_array = true;
                }
                k if k.starts_with("core_") => {
                    let suffix = &k["core_".len()..];
                    if let Ok(idx) = suffix.parse::<usize>() {
                        if idx >= 16 {
                            return Err(format!(
                                "Line {}: '{}' index exceeds maximum core index (0..=15)",
                                line_num, k
                            ));
                        }
                        let v_opt = parse_optional_i16(k, line_num, val)?;
                        sparse_entries.push((idx, v_opt));
                    } else if is_safe_key_ident(key) {
                        warnings.push(format!(
                            "Line {}: unknown configuration key '{}'",
                            line_num, key
                        ));
                    } else {
                        warnings.push(format!("Line {}: unknown configuration key", line_num));
                    }
                }
                "gfx_co_margin" => {
                    cfg.gfx_co_margin = parse_optional_i16(key, line_num, val)?;
                }
                "tdc_soc_limit_a" => {
                    cfg.tdc_soc_limit_a = parse_optional_u32(key, line_num, val)?;
                }
                "edc_soc_limit_a" => {
                    cfg.edc_soc_limit_a = parse_optional_u32(key, line_num, val)?;
                }
                "pbo_scalar" => {
                    cfg.pbo_scalar = parse_optional_u32(key, line_num, val)?;
                }
                "prochot_ramp_ms" => {
                    cfg.prochot_ramp_ms = parse_optional_u32(key, line_num, val)?;
                }
                "pstate_epp" => {
                    cfg.pstate_epp = parse_optional_string(key, line_num, val)?;
                }
                "pstate_governor" => {
                    cfg.pstate_governor = parse_optional_string(key, line_num, val)?;
                }
                "scaling_min_freq_mhz" => {
                    cfg.scaling_min_freq_mhz = parse_optional_u32(key, line_num, val)?;
                }
                "scaling_max_freq_mhz" => {
                    cfg.scaling_max_freq_mhz = parse_optional_u32(key, line_num, val)?;
                }
                "cpu_boost" => {
                    cfg.cpu_boost = parse_optional_bool(key, line_num, val)?;
                }
                "dynamic_epp" => {
                    cfg.dynamic_epp = parse_optional_bool(key, line_num, val)?;
                }
                "igpu_dpm_level" => {
                    cfg.igpu_dpm_level = parse_optional_string(key, line_num, val)?;
                }
                _ => {
                    if is_safe_key_ident(key) {
                        warnings.push(format!(
                            "Line {}: unknown configuration key '{}'",
                            line_num, key
                        ));
                    } else {
                        warnings.push(format!("Line {}: unknown configuration key", line_num));
                    }
                }
            }
        }

        if !sparse_entries.is_empty() {
            if has_core_offsets_array {
                warnings.push(
                    "Both 'core_offsets' and 'core_N' keys present; sparse 'core_N' keys override matching indices in 'core_offsets'"
                        .to_string(),
                );
            }
            for (idx, v_opt) in sparse_entries {
                match v_opt {
                    Some(v) => {
                        cfg.sparse_core_offsets.insert(idx, v);
                    }
                    None => {
                        cfg.sparse_core_offsets.remove(&idx);
                    }
                }
            }
        }

        if let Err(validation_errors) = cfg.validate() {
            return Err(validation_errors.join("; "));
        }

        Ok((cfg, warnings))
    }

    /// Parses a TOML configuration string into `CpuAdjustConfig`, logging any warnings to stderr.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn parse_toml(content: &str) -> Result<Self, String> {
        let (cfg, warnings) = Self::parse_toml_with_warnings(content)?;
        for w in &warnings {
            eprintln!("Config warning: {}", w);
        }
        Ok(cfg)
    }

    /// Serializes the configuration to a documented TOML string.
    /// Always starts with a header comment so a valid configuration file is never zero-length.
    /// Preserves `None` fields as comments so they round-trip as `None`.
    pub fn to_toml_string(&self) -> String {
        let mut out = String::new();
        out.push_str("# CPUAdjust Configuration — AMD Ryzen (AM5)\n");
        out.push_str("# Monitored and applied automatically by cpu-adjust.service\n\n");
        out.push_str("[cpu]\n");
        match &self.cpu_model {
            Some(m) => out.push_str(&format!("cpu_model = \"{}\"\n\n", m)),
            None => out.push_str("# cpu_model = \"\"\n\n"),
        }
        out.push_str("[limits]\n");
        match self.tctl_max_c {
            Some(t) => out.push_str(&format!("tctl_max_c = {}\n", t)),
            None => out.push_str("# tctl_max_c = 90\n"),
        }
        match self.ppt_limit_w {
            Some(p) => out.push_str(&format!("ppt_limit_w = {}\n", p)),
            None => out.push_str("# ppt_limit_w = 142\n"),
        }
        match self.tdc_limit_a {
            Some(t) => out.push_str(&format!("tdc_limit_a = {}\n", t)),
            None => out.push_str("# tdc_limit_a = 110\n"),
        }
        match self.edc_limit_a {
            Some(e) => out.push_str(&format!("edc_limit_a = {}\n", e)),
            None => out.push_str("# edc_limit_a = 170\n"),
        }
        out.push_str(&format!(
            "poll_interval_secs = {}\n\n",
            self.poll_interval_secs
        ));

        out.push_str("[curve_optimizer]\n");
        out.push_str(
            "# Curve Optimizer offsets (counts, ~3-5mV per count; negative = undervolt)\n",
        );
        match self.all_core_offset {
            Some(v) => out.push_str(&format!("all_core_offset = {}\n", v)),
            None => out.push_str("# all_core_offset = -10\n"),
        }
        if self.core_offsets.is_empty() {
            out.push_str("# core_offsets = [0, 0, 0, 0, 0, 0, 0, 0]\n");
        } else {
            let list = self
                .core_offsets
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("core_offsets = [{}]\n", list));
        }
        if self.sparse_core_offsets.is_empty() {
            out.push_str("# core_0 = -10\n");
        } else {
            for (&idx, &v) in &self.sparse_core_offsets {
                out.push_str(&format!("core_{} = {}\n", idx, v));
            }
        }

        out.push_str("\n[smu_advanced]\n");
        match self.gfx_co_margin {
            Some(m) => out.push_str(&format!("gfx_co_margin = {}\n", m)),
            None => out.push_str("# gfx_co_margin = 0\n"),
        }
        match self.tdc_soc_limit_a {
            Some(a) => out.push_str(&format!("tdc_soc_limit_a = {}\n", a)),
            None => out.push_str("# tdc_soc_limit_a = 30\n"),
        }
        match self.edc_soc_limit_a {
            Some(a) => out.push_str(&format!("edc_soc_limit_a = {}\n", a)),
            None => out.push_str("# edc_soc_limit_a = 45\n"),
        }
        match self.pbo_scalar {
            Some(s) => out.push_str(&format!("pbo_scalar = {}\n", s)),
            None => out.push_str("# pbo_scalar = 1\n"),
        }
        match self.prochot_ramp_ms {
            Some(ms) => out.push_str(&format!("prochot_ramp_ms = {}\n", ms)),
            None => out.push_str("# prochot_ramp_ms = 20\n"),
        }

        out.push_str("\n[amd_pstate]\n");
        match &self.pstate_epp {
            Some(epp) => out.push_str(&format!("pstate_epp = \"{}\"\n", epp)),
            None => out.push_str("# pstate_epp = \"balance_performance\"\n"),
        }
        match &self.pstate_governor {
            Some(gov) => out.push_str(&format!("pstate_governor = \"{}\"\n", gov)),
            None => out.push_str("# pstate_governor = \"powersave\"\n"),
        }
        match self.scaling_min_freq_mhz {
            Some(f) => out.push_str(&format!("scaling_min_freq_mhz = {}\n", f)),
            None => out.push_str("# scaling_min_freq_mhz = 3000\n"),
        }
        match self.scaling_max_freq_mhz {
            Some(f) => out.push_str(&format!("scaling_max_freq_mhz = {}\n", f)),
            None => out.push_str("# scaling_max_freq_mhz = 5660\n"),
        }
        match self.cpu_boost {
            Some(b) => out.push_str(&format!("cpu_boost = {}\n", b)),
            None => out.push_str("# cpu_boost = true\n"),
        }
        match self.dynamic_epp {
            Some(d) => out.push_str(&format!("dynamic_epp = {}\n", d)),
            None => out.push_str("# dynamic_epp = false\n"),
        }

        out.push_str("\n[igpu]\n");
        match &self.igpu_dpm_level {
            Some(lvl) => out.push_str(&format!("igpu_dpm_level = \"{}\"\n", lvl)),
            None => out.push_str("# igpu_dpm_level = \"auto\"\n"),
        }
        out
    }

    /// Hardened daemon config reader:
    /// - Opens with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`.
    /// - Verifies `S_ISREG` via `fstat`.
    /// - Uses `LOCK_SH | LOCK_NB` only opportunistically so an untrusted lock holder can never DoS the reader.
    /// - Compares pre-read and post-read `fstat` `(ino, size, mtime, ctime)` and retries if anything changed.
    /// - Treats a 0-byte / whitespace-only file as `ConfigLoadError::Transient` (incomplete write).
    /// - Distinguishes `Transient`, `InvalidFile`, and `ParseOrValidate` errors.
    pub fn load_from_path_for_daemon(
        path: &Path,
    ) -> Result<(Self, Vec<String>, Option<SystemTime>), ConfigLoadError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            use std::os::unix::io::AsRawFd;

            let mut file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(O_NOFOLLOW | O_NONBLOCK)
                .open(path)
                .map_err(|e| {
                    if e.raw_os_error() == Some(ELOOP) {
                        ConfigLoadError::InvalidFile(format!(
                            "Refusing to read config {}: path is a symlink",
                            path.display()
                        ))
                    } else if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                    ) {
                        ConfigLoadError::Transient(format!(
                            "Transient error opening config file {}: {}",
                            path.display(),
                            e
                        ))
                    } else {
                        ConfigLoadError::InvalidFile(format!(
                            "Failed to open config file {}: {}",
                            path.display(),
                            e
                        ))
                    }
                })?;

            let meta = file.metadata().map_err(|e| {
                ConfigLoadError::InvalidFile(format!(
                    "Failed to fstat config file {}: {}",
                    path.display(),
                    e
                ))
            })?;
            if !meta.file_type().is_file() || (meta.mode() & S_IFMT) != S_IFREG {
                return Err(ConfigLoadError::InvalidFile(format!(
                    "Refusing to read config {}: not a regular file",
                    path.display()
                )));
            }

            let _opportunistic_lock =
                FlockGuard::try_acquire_shared_opportunistic(file.as_raw_fd());

            let mut consistent_read: Option<(Vec<u8>, Option<SystemTime>)> = None;
            for attempt in 0..5 {
                let meta1 = file.metadata().map_err(|e| {
                    ConfigLoadError::Transient(format!(
                        "Failed to fstat config file {}: {}",
                        path.display(),
                        e
                    ))
                })?;
                if !meta1.file_type().is_file() || (meta1.mode() & S_IFMT) != S_IFREG {
                    return Err(ConfigLoadError::InvalidFile(format!(
                        "Refusing to read config {}: not a regular file",
                        path.display()
                    )));
                }
                if meta1.len() > MAX_CONFIG_BYTES {
                    return Err(ConfigLoadError::InvalidFile(format!(
                        "Refusing to read config {}: file size ({} bytes) exceeds 64 KiB limit",
                        path.display(),
                        meta1.len()
                    )));
                }

                file.seek(SeekFrom::Start(0)).map_err(|e| {
                    ConfigLoadError::Transient(format!(
                        "Failed to seek config file {}: {}",
                        path.display(),
                        e
                    ))
                })?;
                let mut buf = Vec::with_capacity((meta1.len() as usize).min(65536));
                (&file)
                    .take(MAX_CONFIG_BYTES + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| {
                        ConfigLoadError::Transient(format!(
                            "Failed to read config file {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                if buf.len() as u64 > MAX_CONFIG_BYTES {
                    return Err(ConfigLoadError::InvalidFile(format!(
                        "Refusing to read config {}: content exceeds 64 KiB limit",
                        path.display()
                    )));
                }

                let meta2 = file.metadata().map_err(|e| {
                    ConfigLoadError::Transient(format!(
                        "Failed to fstat config file after read {}: {}",
                        path.display(),
                        e
                    ))
                })?;
                let sig1 = (
                    meta1.ino(),
                    meta1.len(),
                    meta1.mtime(),
                    meta1.mtime_nsec(),
                    meta1.ctime(),
                    meta1.ctime_nsec(),
                );
                let sig2 = (
                    meta2.ino(),
                    meta2.len(),
                    meta2.mtime(),
                    meta2.mtime_nsec(),
                    meta2.ctime(),
                    meta2.ctime_nsec(),
                );
                if sig1 == sig2 && buf.len() as u64 == meta2.len() {
                    consistent_read = Some((buf, meta2.modified().ok()));
                    break;
                }
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }

            let (buf, mtime) = consistent_read.ok_or_else(|| {
                ConfigLoadError::Transient(format!(
                    "Configuration file {} changed mid-read; will retry on next poll",
                    path.display()
                ))
            })?;

            let content = String::from_utf8(buf).map_err(|_| {
                ConfigLoadError::ParseOrValidate(format!(
                    "Failed to read config file {}: invalid UTF-8",
                    path.display()
                ))
            })?;
            if content.trim().is_empty() {
                return Err(ConfigLoadError::Transient(format!(
                    "Configuration file {} is empty (incomplete write)",
                    path.display()
                )));
            }
            let (cfg, warnings) = Self::parse_toml_with_warnings(&content)
                .map_err(ConfigLoadError::ParseOrValidate)?;
            Ok((cfg, warnings, mtime))
        }
        #[cfg(not(unix))]
        {
            let meta = fs::metadata(path).map_err(|e| {
                ConfigLoadError::InvalidFile(format!(
                    "Failed to stat config file {}: {}",
                    path.display(),
                    e
                ))
            })?;
            if meta.len() > MAX_CONFIG_BYTES {
                return Err(ConfigLoadError::InvalidFile(format!(
                    "Refusing to read config {}: file size exceeds 64 KiB limit",
                    path.display()
                )));
            }
            let mtime = meta.modified().ok();
            let content = fs::read_to_string(path).map_err(|e| {
                ConfigLoadError::Transient(format!(
                    "Failed to read config file {}: {}",
                    path.display(),
                    e
                ))
            })?;
            if content.trim().is_empty() {
                return Err(ConfigLoadError::Transient(format!(
                    "Configuration file {} is empty (incomplete write)",
                    path.display()
                )));
            }
            let (cfg, warnings) = Self::parse_toml_with_warnings(&content)
                .map_err(ConfigLoadError::ParseOrValidate)?;
            Ok((cfg, warnings, mtime))
        }
    }

    /// Hardened config reader returning a `String` error for CLI/TUI/GUI callers.
    pub fn load_from_path_with_warnings_and_mtime(
        path: &Path,
    ) -> Result<(Self, Vec<String>, Option<SystemTime>), String> {
        Self::load_from_path_for_daemon(path).map_err(|e| e.message().to_string())
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let (cfg, warnings, _) = Self::load_from_path_with_warnings_and_mtime(path)?;
        for w in &warnings {
            eprintln!("Config warning ({}): {}", path.display(), w);
        }
        Ok(cfg)
    }

    /// Write-to-temp-then-rename fallback used ONLY when the target file does not yet exist
    /// and the caller owns (or is root in) the parent directory.
    /// Creates the file with mode `0660` (`fchmod` unaffected by `umask`) and, when running as root,
    /// `fchown`s to `root:cpu-adjust` (if the `cpu-adjust` group exists).
    fn save_via_temp_rename(path: &Path, content: &str) -> Result<(), String> {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(13)
                {
                    config_permission_hint(path)
                } else {
                    format!("Failed to create directory {}: {}", parent.display(), e)
                }
            })?;
        }
        #[cfg(unix)]
        let euid = {
            use std::os::unix::fs::MetadataExt;
            let parent_meta = fs::symlink_metadata(parent).map_err(|e| {
                format!(
                    "Failed to stat parent directory {}: {}",
                    parent.display(),
                    e
                )
            })?;
            if parent_meta.file_type().is_symlink() || !parent_meta.file_type().is_dir() {
                return Err(format!(
                    "Refusing to create config in {}: parent is not a regular directory",
                    parent.display()
                ));
            }
            let euid = unsafe { geteuid() };
            if euid != 0 && parent_meta.uid() != euid {
                return Err(config_permission_hint(path));
            }
            euid
        };

        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config.toml");
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_file_name(format!(
            ".{}.tmp.{}.{}.{}",
            file_name,
            std::process::id(),
            nanos,
            seq
        ));

        #[cfg(unix)]
        let mut tmp_file = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(O_NOFOLLOW)
                .mode(0o660)
                .open(&tmp_path)
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(13)
                    {
                        config_permission_hint(path)
                    } else {
                        format!(
                            "Failed to create temporary config file {}: {}",
                            tmp_path.display(),
                            e
                        )
                    }
                })?
        };
        #[cfg(not(unix))]
        let mut tmp_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(13)
                {
                    config_permission_hint(path)
                } else {
                    format!(
                        "Failed to create temporary config file {}: {}",
                        tmp_path.display(),
                        e
                    )
                }
            })?;

        let write_and_rename = (|| -> Result<(), String> {
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let fd = tmp_file.as_raw_fd();
                if unsafe { fchmod(fd, 0o660) } != 0 {
                    return Err(format!(
                        "Failed to set mode 0660 on temporary config file {}",
                        tmp_path.display()
                    ));
                }
                if euid == 0 {
                    if let Some(gid) = lookup_group_gid_from(Path::new("/etc/group"), "cpu-adjust")
                    {
                        if unsafe { fchown(fd, 0, gid) } != 0 {
                            eprintln!(
                                "Warning: failed to fchown {} to group cpu-adjust (gid {})",
                                path.display(),
                                gid
                            );
                        }
                    } else {
                        eprintln!(
                            "Warning: group 'cpu-adjust' not found in /etc/group while creating {}; run 'sudo ./scripts/install.sh' to create the group",
                            path.display()
                        );
                    }
                }
            }
            tmp_file.write_all(content.as_bytes()).map_err(|e| {
                format!(
                    "Failed to write temporary config file {}: {}",
                    tmp_path.display(),
                    e
                )
            })?;
            tmp_file.sync_all().map_err(|e| {
                format!(
                    "Failed to fsync temporary config file {}: {}",
                    tmp_path.display(),
                    e
                )
            })?;
            drop(tmp_file);
            fs::rename(&tmp_path, path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(13)
                {
                    config_permission_hint(path)
                } else {
                    format!(
                        "Failed to atomically replace config file {}: {}",
                        path.display(),
                        e
                    )
                }
            })?;
            Ok(())
        })();

        if let Err(err) = write_and_rename {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Ok(dir_file) = fs::File::open(parent) {
            let _ = dir_file.sync_all();
        }
        Ok(())
    }

    /// Validates and saves the configuration to `path`:
    /// - If `path` already exists, opens with `O_RDWR | O_NOFOLLOW`, verifies `S_ISREG` via `fstat`,
    ///   takes an exclusive `flock`, writes from offset 0 first, truncates (`set_len(new_len)`), `fsync`s, and unlocks.
    /// - If `path` does not exist and the caller owns the parent directory (or is root), uses
    ///   `save_via_temp_rename` with `fsync` and automatic temp cleanup on failure.
    #[allow(dead_code)]
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        self.validate().map_err(|errs| errs.join("; "))?;
        let content = self.to_toml_string();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            use std::os::unix::io::AsRawFd;

            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NOFOLLOW | O_NONBLOCK)
                .open(path)
            {
                Ok(mut file) => {
                    let meta = file.metadata().map_err(|e| {
                        format!("Failed to fstat config file {}: {}", path.display(), e)
                    })?;
                    if !meta.file_type().is_file() || (meta.mode() & S_IFMT) != S_IFREG {
                        return Err(format!(
                            "Refusing to write config {}: not a regular file",
                            path.display()
                        ));
                    }
                    let _lock = FlockGuard::acquire_exclusive(file.as_raw_fd())?;
                    file.seek(SeekFrom::Start(0)).map_err(|e| {
                        format!("Failed to seek config file {}: {}", path.display(), e)
                    })?;
                    file.write_all(content.as_bytes()).map_err(|e| {
                        format!("Failed to write config file {}: {}", path.display(), e)
                    })?;
                    file.set_len(content.len() as u64).map_err(|e| {
                        format!(
                            "Failed to set length on config file {}: {}",
                            path.display(),
                            e
                        )
                    })?;
                    file.sync_all().map_err(|e| {
                        format!("Failed to fsync config file {}: {}", path.display(), e)
                    })?;
                    Ok(())
                }
                Err(e) if e.raw_os_error() == Some(ELOOP) => Err(format!(
                    "Refusing to write config {}: path is a symlink",
                    path.display()
                )),
                Err(e)
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(13) =>
                {
                    Err(config_permission_hint(path))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    Self::save_via_temp_rename(path, &content)
                }
                Err(e) => Err(format!(
                    "Failed to open config file {} for writing: {}",
                    path.display(),
                    e
                )),
            }
        }
        #[cfg(not(unix))]
        {
            Self::save_via_temp_rename(path, &content)
        }
    }

    /// Replaces the entire configuration file under an exclusive `flock` WITHOUT reading/parsing
    /// the existing content first. Used by `cpu-adjust preset <name> --force` and the GUI's
    /// confirmed Reset-to-Defaults recovery when the existing config file is damaged or fails to parse.
    pub fn overwrite_file_forced<F>(path: &Path, build: F) -> Result<Self, String>
    where
        F: FnOnce(&mut Self) -> Result<(), String>,
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            use std::os::unix::io::AsRawFd;

            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NOFOLLOW | O_NONBLOCK)
                .open(path)
            {
                Ok(mut file) => {
                    let meta = file.metadata().map_err(|e| {
                        format!("Failed to fstat config file {}: {}", path.display(), e)
                    })?;
                    if !meta.file_type().is_file() || (meta.mode() & S_IFMT) != S_IFREG {
                        return Err(format!(
                            "Refusing to write config {}: not a regular file",
                            path.display()
                        ));
                    }
                    let _lock = FlockGuard::acquire_exclusive(file.as_raw_fd())?;
                    let mut cfg = Self::default();
                    build(&mut cfg)?;
                    cfg.validate().map_err(|errs| errs.join("; "))?;
                    let serialized = cfg.to_toml_string();

                    file.seek(SeekFrom::Start(0)).map_err(|e| {
                        format!("Failed to seek config file {}: {}", path.display(), e)
                    })?;
                    file.write_all(serialized.as_bytes()).map_err(|e| {
                        format!("Failed to write config file {}: {}", path.display(), e)
                    })?;
                    file.set_len(serialized.len() as u64).map_err(|e| {
                        format!(
                            "Failed to set length on config file {}: {}",
                            path.display(),
                            e
                        )
                    })?;
                    file.sync_all().map_err(|e| {
                        format!("Failed to fsync config file {}: {}", path.display(), e)
                    })?;
                    Ok(cfg)
                }
                Err(e) if e.raw_os_error() == Some(ELOOP) => Err(format!(
                    "Refusing to update config {}: path is a symlink",
                    path.display()
                )),
                Err(e)
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(13) =>
                {
                    Err(config_permission_hint(path))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let mut cfg = Self::default();
                    build(&mut cfg)?;
                    cfg.validate().map_err(|errs| errs.join("; "))?;
                    let serialized = cfg.to_toml_string();
                    Self::save_via_temp_rename(path, &serialized)?;
                    Ok(cfg)
                }
                Err(e) => Err(format!(
                    "Failed to open config file {}: {}",
                    path.display(),
                    e
                )),
            }
        }
        #[cfg(not(unix))]
        {
            let mut cfg = Self::default();
            build(&mut cfg)?;
            cfg.save_to_path(path)?;
            Ok(cfg)
        }
    }
}

/// Categorizes errors encountered during `CpuAdjustConfig::update_file_detailed` so callers (GUI/TUI/CLI)
/// can offer "Replace damaged config" for any existing-file load/parse/validation failure (#6, #10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigUpdateError {
    /// The existing configuration file on disk is damaged or unparseable (empty, oversized > 64 KiB,
    /// invalid UTF-8, TOML parse error, or existing range/cross-field validation failure).
    DamagedExistingConfig(String),
    /// Any other failure (permission denied, non-regular file/symlink, I/O error, or validation failure
    /// introduced by the caller's mutation).
    Other(String),
}

impl ConfigUpdateError {
    pub fn message(&self) -> &str {
        match self {
            Self::DamagedExistingConfig(m) | Self::Other(m) => m,
        }
    }
}

impl CpuAdjustConfig {
    /// Shared config-file mutation path used by CLI, TUI, and GUI:
    /// - When `path` exists: opens with `O_RDWR | O_NOFOLLOW`, `fstat`s and requires a regular file,
    ///   acquires an exclusive `flock`, and runs the entire read-modify-validate-serialize-write-truncate-fsync
    ///   cycle under the exclusive lock so concurrent writers cannot lose updates and the file never passes
    ///   through zero length.
    /// - When `path` does not exist: if the caller owns the parent directory (or is root), creates the file
    ///   via `save_via_temp_rename`; otherwise reports a clear error pointing at `scripts/install.sh`.
    pub fn update_file<F>(path: &Path, mutate: F) -> Result<Self, String>
    where
        F: FnOnce(&mut Self) -> Result<(), String>,
    {
        Self::update_file_detailed(path, mutate).map_err(|e| e.message().to_string())
    }

    /// Detailed variant of `update_file` that distinguishes `ConfigUpdateError::DamagedExistingConfig`
    /// (empty file, invalid UTF-8, > 64 KiB, parse error, or invalid existing file) from `ConfigUpdateError::Other`.
    pub fn update_file_detailed<F>(path: &Path, mutate: F) -> Result<Self, ConfigUpdateError>
    where
        F: FnOnce(&mut Self) -> Result<(), String>,
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            use std::os::unix::io::AsRawFd;

            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NOFOLLOW | O_NONBLOCK)
                .open(path)
            {
                Ok(mut file) => {
                    let meta = file.metadata().map_err(|e| {
                        ConfigUpdateError::Other(format!(
                            "Failed to fstat config file {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                    if !meta.file_type().is_file() || (meta.mode() & S_IFMT) != S_IFREG {
                        return Err(ConfigUpdateError::Other(format!(
                            "Refusing to write config {}: not a regular file",
                            path.display()
                        )));
                    }
                    let _lock = FlockGuard::acquire_exclusive(file.as_raw_fd())
                        .map_err(ConfigUpdateError::Other)?;
                    let locked_meta = file.metadata().map_err(|e| {
                        ConfigUpdateError::Other(format!(
                            "Failed to fstat locked config file {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                    if !locked_meta.file_type().is_file()
                        || (locked_meta.mode() & S_IFMT) != S_IFREG
                    {
                        return Err(ConfigUpdateError::Other(format!(
                            "Refusing to write config {}: not a regular file",
                            path.display()
                        )));
                    }
                    if locked_meta.len() > MAX_CONFIG_BYTES {
                        return Err(ConfigUpdateError::DamagedExistingConfig(format!(
                            "Refusing to read config {}: file size ({} bytes) exceeds 64 KiB limit",
                            path.display(),
                            locked_meta.len()
                        )));
                    }
                    file.seek(SeekFrom::Start(0)).map_err(|e| {
                        ConfigUpdateError::Other(format!(
                            "Failed to seek config file {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                    let mut buf = Vec::with_capacity((locked_meta.len() as usize).min(65536));
                    (&file)
                        .take(MAX_CONFIG_BYTES + 1)
                        .read_to_end(&mut buf)
                        .map_err(|e| {
                            ConfigUpdateError::Other(format!(
                                "Failed to read config file {}: {}",
                                path.display(),
                                e
                            ))
                        })?;
                    if buf.len() as u64 > MAX_CONFIG_BYTES {
                        return Err(ConfigUpdateError::DamagedExistingConfig(format!(
                            "Refusing to read config {}: content exceeds 64 KiB limit",
                            path.display()
                        )));
                    }
                    let existing_str = String::from_utf8(buf).map_err(|_| {
                        ConfigUpdateError::DamagedExistingConfig(format!(
                            "Failed to read config file {}: invalid UTF-8",
                            path.display()
                        ))
                    })?;
                    if existing_str.trim().is_empty() {
                        return Err(ConfigUpdateError::DamagedExistingConfig(format!(
                            "Configuration file {} is empty (incomplete or damaged write); use 'cpu-adjust preset stock --force' or Reset to Defaults in the GUI to replace it",
                            path.display()
                        )));
                    }
                    let (mut cfg, warnings) = Self::parse_toml_with_warnings(&existing_str)
                        .map_err(ConfigUpdateError::DamagedExistingConfig)?;
                    for w in &warnings {
                        eprintln!("Config warning ({}): {}", path.display(), w);
                    }
                    let existing_had_validation_err = cfg.validate().is_err();

                    mutate(&mut cfg).map_err(|e| {
                        if existing_had_validation_err {
                            ConfigUpdateError::DamagedExistingConfig(e)
                        } else {
                            ConfigUpdateError::Other(e)
                        }
                    })?;
                    cfg.validate().map_err(|errs| {
                        let msg = errs.join("; ");
                        if existing_had_validation_err {
                            ConfigUpdateError::DamagedExistingConfig(msg)
                        } else {
                            ConfigUpdateError::Other(msg)
                        }
                    })?;
                    let serialized = cfg.to_toml_string();

                    file.seek(SeekFrom::Start(0)).map_err(|e| {
                        ConfigUpdateError::Other(format!(
                            "Failed to seek config file {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                    file.write_all(serialized.as_bytes()).map_err(|e| {
                        ConfigUpdateError::Other(format!(
                            "Failed to write config file {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                    file.set_len(serialized.len() as u64).map_err(|e| {
                        ConfigUpdateError::Other(format!(
                            "Failed to set length on config file {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                    file.sync_all().map_err(|e| {
                        ConfigUpdateError::Other(format!(
                            "Failed to fsync config file {}: {}",
                            path.display(),
                            e
                        ))
                    })?;
                    Ok(cfg)
                }
                Err(e) if e.raw_os_error() == Some(ELOOP) => {
                    Err(ConfigUpdateError::Other(format!(
                        "Refusing to update config {}: path is a symlink",
                        path.display()
                    )))
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        || e.raw_os_error() == Some(13) =>
                {
                    Err(ConfigUpdateError::Other(config_permission_hint(path)))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let mut cfg = Self::default();
                    mutate(&mut cfg).map_err(ConfigUpdateError::Other)?;
                    cfg.validate()
                        .map_err(|errs| ConfigUpdateError::Other(errs.join("; ")))?;
                    let serialized = cfg.to_toml_string();
                    Self::save_via_temp_rename(path, &serialized)
                        .map_err(ConfigUpdateError::Other)?;
                    Ok(cfg)
                }
                Err(e) => Err(ConfigUpdateError::Other(format!(
                    "Failed to open config file {}: {}",
                    path.display(),
                    e
                ))),
            }
        }
        #[cfg(not(unix))]
        {
            let mut cfg = Self::load_from_path(path).unwrap_or_default();
            mutate(&mut cfg).map_err(ConfigUpdateError::Other)?;
            cfg.save_to_path(path).map_err(ConfigUpdateError::Other)?;
            Ok(cfg)
        }
    }

    /// Applies a named hardware preset using explicit CPPC preferred-core rankings.
    pub fn apply_preset_with_rankings(
        &mut self,
        preset_id: &str,
        rankings: &[u32],
    ) -> Result<&'static str, String> {
        let _n = rankings.len().clamp(1, 16);
        match preset_id {
            "daily" | "safe_daily" => {
                self.tctl_max_c = Some(90);
                self.ppt_limit_w = None;
                self.tdc_limit_a = None;
                self.edc_limit_a = None;
                self.all_core_offset = Some(-10);
                self.core_offsets.clear();
                self.sparse_core_offsets.clear();
                Ok("Daily Validated (90°C, -10 All-Core)")
            }
            "cppc_tiered" | "tiered" => {
                let offsets = derive_cppc_tiered_offsets(rankings)?;
                self.tctl_max_c = Some(90);
                self.ppt_limit_w = None;
                self.tdc_limit_a = None;
                self.edc_limit_a = None;
                self.all_core_offset = None;
                self.core_offsets = offsets;
                self.sparse_core_offsets.clear();
                Ok("CPPC Preferred-Core Tiered (90°C, Gold -10 / Silver -12 / Rest -15)")
            }
            "eco_88w" | "eco" => {
                self.tctl_max_c = Some(85);
                self.ppt_limit_w = Some(88);
                self.tdc_limit_a = Some(75);
                self.edc_limit_a = Some(150);
                self.all_core_offset = Some(-10);
                self.core_offsets.clear();
                self.sparse_core_offsets.clear();
                Ok("Eco 65W-Class Profile (85°C, 88W PPT / 75A TDC / 150A EDC, -10 All-Core)")
            }
            "stock" | "default" => {
                self.tctl_max_c = None;
                self.ppt_limit_w = None;
                self.tdc_limit_a = None;
                self.edc_limit_a = None;
                self.all_core_offset = None;
                self.core_offsets.clear();
                self.sparse_core_offsets.clear();
                self.gfx_co_margin = None;
                self.tdc_soc_limit_a = None;
                self.edc_soc_limit_a = None;
                self.pbo_scalar = None;
                self.prochot_ramp_ms = None;
                self.pstate_epp = None;
                self.pstate_governor = None;
                self.scaling_min_freq_mhz = None;
                self.scaling_max_freq_mhz = None;
                self.cpu_boost = None;
                self.dynamic_epp = None;
                self.igpu_dpm_level = None;
                Ok("BIOS / Firmware Defaults (Clears all managed SMU limits, CO, P-State & iGPU settings; reboot restores defaults)")
            }
            other => Err(format!(
                "Unknown preset '{}'. Valid presets: daily, cppc_tiered, eco_88w, stock",
                other
            )),
        }
    }

    /// Applies a named hardware preset using topology and CPPC rankings read from `cpu_root`
    /// (e.g. `/sys/devices/system/cpu`).
    pub fn apply_preset_from_sysfs(
        &mut self,
        preset_id: &str,
        cpu_root: &Path,
    ) -> Result<&'static str, String> {
        let topos = crate::smu::topology::read_core_topologies_from(cpu_root);
        if matches!(preset_id, "cppc_tiered" | "tiered") {
            crate::smu::topology::validate_per_core_co_topology_from(cpu_root)?;
            let rankings: Vec<u32> = topos.iter().map(|t| t.cppc_ranking).collect();
            return self.apply_preset_with_rankings(preset_id, &rankings);
        }
        let num_cores = if !topos.is_empty() {
            topos.len()
        } else if !self.core_offsets.is_empty() {
            self.core_offsets.len()
        } else {
            8
        };
        self.apply_preset_for_cores(preset_id, num_cores)
    }

    /// Applies a named hardware preset using an explicit core count (for non-CPPC presets)
    /// or real sysfs CPPC rankings (for `cppc_tiered`).
    pub fn apply_preset_for_cores(
        &mut self,
        preset_id: &str,
        num_cores: usize,
    ) -> Result<&'static str, String> {
        if matches!(preset_id, "cppc_tiered" | "tiered") {
            return self.apply_preset_from_sysfs(preset_id, Path::new("/sys/devices/system/cpu"));
        }
        let n = num_cores.clamp(1, 16);
        let dummy_rankings = vec![0u32; n];
        self.apply_preset_with_rankings(preset_id, &dummy_rankings)
    }

    /// Applies a named hardware preset using the current `core_offsets` length (or 8 cores if empty).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn apply_preset(&mut self, preset_id: &str) -> Result<&'static str, String> {
        let num_cores = if self.core_offsets.is_empty() {
            8
        } else {
            self.core_offsets.len()
        };
        self.apply_preset_for_cores(preset_id, num_cores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_is_pure_noop() {
        let cfg = CpuAdjustConfig::default();
        assert_eq!(cfg.tctl_max_c, None);
        assert_eq!(cfg.ppt_limit_w, None);
        assert_eq!(cfg.tdc_limit_a, None);
        assert_eq!(cfg.edc_limit_a, None);
        assert!(cfg.core_offsets.is_empty());
        assert_eq!(cfg.gfx_co_margin, None);
        assert_eq!(cfg.tdc_soc_limit_a, None);
        assert_eq!(cfg.edc_soc_limit_a, None);
        assert_eq!(cfg.pbo_scalar, None);
        assert_eq!(cfg.prochot_ramp_ms, None);
        assert_eq!(cfg.pstate_epp, None);
        assert_eq!(cfg.pstate_governor, None);
        assert_eq!(cfg.scaling_min_freq_mhz, None);
        assert_eq!(cfg.scaling_max_freq_mhz, None);
        assert_eq!(cfg.cpu_boost, None);
        assert_eq!(cfg.dynamic_epp, None);
        assert_eq!(cfg.igpu_dpm_level, None);

        // Parsing an empty string or a serialized default config must also produce the pure no-op default
        let empty_parsed = CpuAdjustConfig::parse_toml("").expect("empty config should parse");
        assert_eq!(empty_parsed, cfg);

        let serialized_default = cfg.to_toml_string();
        assert!(!serialized_default.contains("\ncore_0 ="));
        let roundtripped_default = CpuAdjustConfig::parse_toml(&serialized_default)
            .expect("serialized default should parse");
        assert_eq!(roundtripped_default, cfg);
    }

    #[test]
    fn test_none_roundtrip_for_every_optional_field() {
        // Start with all fields populated, then test clearing each optional field one by one
        let mut full = CpuAdjustConfig {
            cpu_model: Some("AMD Ryzen 7 7700X 8-Core Processor".to_string()),
            tctl_max_c: Some(88),
            ppt_limit_w: Some(120),
            tdc_limit_a: Some(95),
            edc_limit_a: Some(150),
            poll_interval_secs: 30,
            all_core_offset: Some(-10),
            core_offsets: vec![-10, -12, -15, -15, -8, -12, -8, -15],
            sparse_core_offsets: BTreeMap::new(),
            gfx_co_margin: Some(-10),
            tdc_soc_limit_a: Some(30),
            edc_soc_limit_a: Some(45),
            pbo_scalar: Some(4),
            prochot_ramp_ms: Some(20),
            pstate_epp: Some("balance_performance".to_string()),
            pstate_governor: Some("powersave".to_string()),
            scaling_min_freq_mhz: Some(3000),
            scaling_max_freq_mhz: Some(5500),
            cpu_boost: Some(true),
            dynamic_epp: Some(false),
            igpu_dpm_level: Some("profile_standard".to_string()),
        };

        let s = full.to_toml_string();
        assert!(!s.contains("\ncore_0 ="));
        let parsed = CpuAdjustConfig::parse_toml(&s).expect("full should parse");
        assert_eq!(parsed, full);

        // Now verify each optional field round-trips as None when unset
        macro_rules! check_none_roundtrip {
            ($field:ident) => {{
                let mut c = full.clone();
                c.$field = None;
                let toml = c.to_toml_string();
                let reparsed =
                    CpuAdjustConfig::parse_toml(&toml).expect("should parse with field None");
                assert_eq!(
                    reparsed.$field,
                    None,
                    "Field {} failed None round-trip",
                    stringify!($field)
                );
                assert_eq!(reparsed, c);
            }};
        }

        check_none_roundtrip!(cpu_model);
        check_none_roundtrip!(tctl_max_c);
        check_none_roundtrip!(ppt_limit_w);
        check_none_roundtrip!(tdc_limit_a);
        check_none_roundtrip!(edc_limit_a);
        check_none_roundtrip!(all_core_offset);
        check_none_roundtrip!(gfx_co_margin);
        check_none_roundtrip!(tdc_soc_limit_a);
        check_none_roundtrip!(edc_soc_limit_a);
        check_none_roundtrip!(pbo_scalar);
        check_none_roundtrip!(prochot_ramp_ms);
        check_none_roundtrip!(pstate_epp);
        check_none_roundtrip!(pstate_governor);
        check_none_roundtrip!(scaling_min_freq_mhz);
        check_none_roundtrip!(scaling_max_freq_mhz);
        check_none_roundtrip!(cpu_boost);
        check_none_roundtrip!(dynamic_epp);
        check_none_roundtrip!(igpu_dpm_level);

        full.core_offsets.clear();
        let toml = full.to_toml_string();
        let reparsed =
            CpuAdjustConfig::parse_toml(&toml).expect("empty core_offsets should round-trip");
        assert!(reparsed.core_offsets.is_empty());
        assert_eq!(reparsed, full);
    }

    #[test]
    fn test_range_validation_and_governor_epp_conflict() {
        let err = CpuAdjustConfig::parse_toml("tctl_max_c = 100").unwrap_err();
        assert!(
            err.contains("tctl_max_c") && err.contains("45..=95"),
            "got: {}",
            err
        );

        let err = CpuAdjustConfig::parse_toml("ppt_limit_w = 500").unwrap_err();
        assert!(
            err.contains("ppt_limit_w") && err.contains("35..=230"),
            "got: {}",
            err
        );

        let err = CpuAdjustConfig::parse_toml("core_offsets = [-10, -60]").unwrap_err();
        assert!(
            err.contains("core_offsets[1]") && err.contains("-50..=10"),
            "got: {}",
            err
        );

        let err = CpuAdjustConfig::parse_toml("pbo_scalar = 15").unwrap_err();
        assert!(
            err.contains("pbo_scalar") && err.contains("1..=10"),
            "got: {}",
            err
        );

        let err = CpuAdjustConfig::parse_toml(
            "pstate_governor = \"performance\"\npstate_epp = \"balance_power\"",
        )
        .unwrap_err();
        assert!(
            err.contains("pstate_epp") && err.contains("powersave"),
            "got: {}",
            err
        );

        let err =
            CpuAdjustConfig::parse_toml("scaling_min_freq_mhz = 5000\nscaling_max_freq_mhz = 4000")
                .unwrap_err();
        assert!(err.contains("scaling_min_freq_mhz"), "got: {}", err);
    }

    #[test]
    fn test_quoted_numbers_rejected_and_comments_in_strings_handled() {
        let err = CpuAdjustConfig::parse_toml("tctl_max_c = \"90\"").unwrap_err();
        assert!(err.contains("unquoted integer"), "got: {}", err);
        assert!(
            !err.contains("\"90\""),
            "error must not echo value: {}",
            err
        );

        let err = CpuAdjustConfig::parse_toml("core_offsets = [\"-10\", -10]").unwrap_err();
        assert!(err.contains("unquoted integer"), "got: {}", err);

        let err = CpuAdjustConfig::parse_toml("cpu_boost = \"true\"").unwrap_err();
        assert!(err.contains("unquoted boolean"), "got: {}", err);

        // A '#' inside a quoted string value should not be stripped as a comment before closing quote,
        // and the error message must never echo the invalid value itself.
        let err = CpuAdjustConfig::parse_toml("pstate_epp = \"balance#invalid\"").unwrap_err();
        assert!(err.contains("pstate_epp is invalid"), "got: {}", err);
        assert!(
            !err.contains("balance#invalid"),
            "error must not echo raw value: {}",
            err
        );

        // Raw line text without '=' must not be echoed in the error message
        let err = CpuAdjustConfig::parse_toml("SECRET_TOKEN_LINE_WITHOUT_EQUALS").unwrap_err();
        assert!(err.contains("Line 1"), "got: {}", err);
        assert!(
            !err.contains("SECRET_TOKEN"),
            "error must not echo raw line text: {}",
            err
        );
    }

    #[test]
    fn test_core_offsets_precedence_and_unknown_key_warnings() {
        let input = "\
tctl_max = 85
all_core_offset = -5
core_offsets = [-10, -10, -10, -10, -10, -10, -10, -10]
core_0 = -25
core_3 = -30
";
        let (cfg, warnings) =
            CpuAdjustConfig::parse_toml_with_warnings(input).expect("should parse with warnings");
        assert_eq!(cfg.all_core_offset, Some(-5));
        assert_eq!(cfg.core_offsets, vec![-10; 8]);
        assert_eq!(cfg.sparse_core_offsets.get(&0), Some(&-25));
        assert_eq!(cfg.sparse_core_offsets.get(&3), Some(&-30));
        assert_eq!(cfg.effective_core_offset(0), Some(-25));
        assert_eq!(cfg.effective_core_offset(1), Some(-10));
        assert_eq!(cfg.effective_core_offset(3), Some(-30));
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("unknown configuration key 'tctl_max'")),
            "expected unknown key warning, got {:?}",
            warnings
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("sparse 'core_N' keys override")),
            "expected core_N precedence warning, got {:?}",
            warnings
        );

        // Sparse core_N with gaps (e.g. editing only core 0 and core 4 when CO is otherwise unset)
        // must round-trip cleanly without padding unmentioned cores with 0!
        let sparse_only = "[curve_optimizer]\ncore_0 = -12\ncore_4 = -20\n";
        let (cfg2, warnings2) =
            CpuAdjustConfig::parse_toml_with_warnings(sparse_only).expect("sparse should parse");
        assert!(warnings2.is_empty(), "got warnings: {:?}", warnings2);
        assert!(cfg2.core_offsets.is_empty());
        assert_eq!(cfg2.all_core_offset, None);
        assert_eq!(cfg2.effective_core_offset(0), Some(-12));
        assert_eq!(cfg2.effective_core_offset(1), None);
        assert_eq!(cfg2.effective_core_offset(4), Some(-20));
        let roundtripped = CpuAdjustConfig::parse_toml(&cfg2.to_toml_string()).unwrap();
        assert_eq!(roundtripped, cfg2);
    }

    #[test]
    fn test_config_example_toml_parses_and_validates() {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
        let example_path = Path::new(&manifest_dir).join("config.example.toml");
        let (cfg, warnings, mtime) =
            CpuAdjustConfig::load_from_path_with_warnings_and_mtime(&example_path)
                .expect("config.example.toml must parse and validate cleanly");
        assert!(
            warnings.is_empty(),
            "config.example.toml must produce zero warnings, got {:?}",
            warnings
        );
        assert!(mtime.is_some(), "fstat mtime must be present");
        assert_eq!(
            cfg,
            CpuAdjustConfig::default(),
            "config.example.toml must equal the pure no-op default"
        );
    }

    #[test]
    fn test_flock_guarded_writer_round_trip_and_hardened_reader() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!(
            "cpu_adjust_test_cfg_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");

        // Initial create (file does not exist yet, caller owns dir)
        let created = CpuAdjustConfig::update_file(&cfg_path, |c| {
            c.tctl_max_c = Some(87);
            Ok(())
        })
        .expect("initial update_file should succeed");
        assert_eq!(created.tctl_max_c, Some(87));
        let inode_before = fs::metadata(&cfg_path).unwrap().ino();

        // Subsequent in-place flock update must preserve inode (works in root:root 0755 dir)
        let updated = CpuAdjustConfig::update_file(&cfg_path, |c| {
            c.ppt_limit_w = Some(105);
            Ok(())
        })
        .expect("in-place update_file should succeed");
        let inode_after = fs::metadata(&cfg_path).unwrap().ino();
        assert_eq!(
            inode_before, inode_after,
            "in-place O_RDWR|O_NOFOLLOW + flock writer must preserve inode"
        );
        assert_eq!(updated.tctl_max_c, Some(87));
        assert_eq!(updated.ppt_limit_w, Some(105));

        // Concurrent writers must serialize under exclusive flock without losing updates
        let shared_path = Arc::new(cfg_path.clone());
        let p1 = Arc::clone(&shared_path);
        let t1 = std::thread::spawn(move || {
            CpuAdjustConfig::update_file(&p1, |c| {
                c.tdc_limit_a = Some(80);
                Ok(())
            })
            .unwrap();
        });
        let p2 = Arc::clone(&shared_path);
        let t2 = std::thread::spawn(move || {
            CpuAdjustConfig::update_file(&p2, |c| {
                c.edc_limit_a = Some(140);
                Ok(())
            })
            .unwrap();
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let loaded = CpuAdjustConfig::load_from_path(&cfg_path).expect("should load saved config");
        assert_eq!(loaded.tctl_max_c, Some(87));
        assert_eq!(loaded.ppt_limit_w, Some(105));
        assert_eq!(loaded.tdc_limit_a, Some(80));
        assert_eq!(loaded.edc_limit_a, Some(140));

        // Symlink refusal for both reader and writer
        let symlink_path = dir.join("symlink_config.toml");
        std::os::unix::fs::symlink(&cfg_path, &symlink_path).unwrap();
        let read_err = CpuAdjustConfig::load_from_path(&symlink_path).unwrap_err();
        assert!(
            read_err.contains("symlink"),
            "reader must refuse symlink, got: {}",
            read_err
        );
        let write_err = CpuAdjustConfig::update_file(&symlink_path, |c| {
            c.tctl_max_c = Some(85);
            Ok(())
        })
        .unwrap_err();
        assert!(
            write_err.contains("symlink"),
            "writer must refuse symlink, got: {}",
            write_err
        );

        // Oversized (> 64 KiB) refusal
        let huge_path = dir.join("huge.toml");
        let huge_content = format!("# {}\ntctl_max_c = 85\n", "a".repeat(70_000));
        fs::write(&huge_path, huge_content).unwrap();
        let huge_err = CpuAdjustConfig::load_from_path(&huge_path).unwrap_err();
        assert!(
            huge_err.contains("64 KiB"),
            "reader must refuse oversized file, got: {}",
            huge_err
        );

        // Zero-length file must be classified as Transient (incomplete write) by daemon reader
        // and rejected by update_file unless overwrite_file_forced is used
        let empty_path = dir.join("empty.toml");
        fs::write(&empty_path, "").unwrap();
        let daemon_empty_res = CpuAdjustConfig::load_from_path_for_daemon(&empty_path);
        assert!(
            matches!(daemon_empty_res, Err(ConfigLoadError::Transient(_))),
            "expected Transient error on 0-byte config, got {:?}",
            daemon_empty_res
        );
        let update_empty_err = CpuAdjustConfig::update_file(&empty_path, |c| {
            c.tctl_max_c = Some(85);
            Ok(())
        })
        .unwrap_err();
        assert!(
            update_empty_err.contains("--force"),
            "got: {}",
            update_empty_err
        );

        // Corrupt/unparseable config can be recovered via overwrite_file_forced
        fs::write(&empty_path, "ppt_limit_w = 99999\n").unwrap();
        let forced = CpuAdjustConfig::overwrite_file_forced(&empty_path, |c| {
            c.apply_preset_for_cores("stock", 8)?;
            Ok(())
        })
        .expect("overwrite_file_forced should replace damaged config");
        assert_eq!(forced, CpuAdjustConfig::default());

        // Daemon reader must not be DoS-able when another process holds an exclusive flock
        use std::os::unix::io::AsRawFd;
        let holder = fs::OpenOptions::new().read(true).open(&cfg_path).unwrap();
        assert_eq!(unsafe { flock(holder.as_raw_fd(), LOCK_EX | LOCK_NB) }, 0);
        let (despite_lock, _, _) = CpuAdjustConfig::load_from_path_for_daemon(&cfg_path)
            .expect("daemon reader must succeed via fstat verification even when LOCK_EX is held");
        assert_eq!(despite_lock.tctl_max_c, Some(87));
        unsafe {
            let _ = flock(holder.as_raw_fd(), LOCK_UN);
        }

        // Verify mode 0660 is enforced on created config regardless of umask
        let mode_bits = fs::metadata(&cfg_path).unwrap().mode() & 0o777;
        assert_eq!(mode_bits, 0o660, "expected mode 0660, got {:o}", mode_bits);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_presets() {
        let mut cfg = CpuAdjustConfig::default();
        let rankings = [191, 176, 176, 181, 196, 186, 196, 171];
        cfg.apply_preset_with_rankings("cppc_tiered", &rankings)
            .unwrap();
        assert_eq!(
            cfg.core_offsets,
            vec![-12, -15, -15, -15, -10, -15, -10, -15]
        );
        assert_eq!(cfg.tctl_max_c, Some(90));

        // Different CPPC ranking order must produce correspondingly different tier assignments
        let alt_rankings = [200, 195, 180, 180, 180, 180, 195, 200];
        cfg.apply_preset_with_rankings("cppc_tiered", &alt_rankings)
            .unwrap();
        assert_eq!(
            cfg.core_offsets,
            vec![-10, -12, -15, -15, -15, -15, -12, -10]
        );

        // Uniform rankings must be refused
        assert!(cfg
            .apply_preset_with_rankings("cppc_tiered", &[180; 8])
            .is_err());

        cfg.pstate_epp = Some("balance_performance".to_string());
        cfg.apply_preset_for_cores("eco_88w", 8).unwrap();
        assert_eq!(cfg.ppt_limit_w, Some(88));
        assert_eq!(cfg.tdc_limit_a, Some(75));
        assert_eq!(cfg.edc_limit_a, Some(150));
        assert_eq!(cfg.tctl_max_c, Some(85));
        assert_eq!(
            cfg.pstate_epp.as_deref(),
            Some("balance_performance"),
            "eco_88w must leave unrelated fields untouched"
        );

        // 'stock' preset must clear all managed limits and CO to None/empty (never write 7700X numbers)
        cfg.apply_preset_for_cores("stock", 8).unwrap();
        assert_eq!(cfg, CpuAdjustConfig::default());

        // 'stock' preset must preserve cpu_model while clearing all managed tunables
        let mut stamped = CpuAdjustConfig::default_for_cpu("AMD Ryzen 9 9900X 12-Core Processor");
        stamped.tctl_max_c = Some(87);
        stamped.all_core_offset = Some(-15);
        stamped.ppt_limit_w = Some(130);
        stamped.apply_preset_for_cores("stock", 12).unwrap();
        assert_eq!(
            stamped,
            CpuAdjustConfig::default_for_cpu("AMD Ryzen 9 9900X 12-Core Processor")
        );

        let serialized_stamped = stamped.to_toml_string();
        assert!(serialized_stamped.contains("cpu_model = \"AMD Ryzen 9 9900X 12-Core Processor\""));
        let reparsed_stamped = CpuAdjustConfig::parse_toml(&serialized_stamped).unwrap();
        assert_eq!(reparsed_stamped, stamped);

        assert!(cfg.apply_preset("invalid_preset").is_err());

        // reset_if_foreign_cpu resets mismatched cpu_model and incompatible legacy configs,
        // while preserving compatible legacy configs and stamping cpu_model.
        let root_2x6 = crate::smu::test_support::unique_temp_dir("cfg_reset_foreign");
        let smu_2x6 = crate::smu::test_support::populate_fake_sysfs_with_ccd_layout(
            &root_2x6,
            &[&[0, 1, 2, 3, 4, 5], &[8, 9, 10, 11, 12, 13]],
            true,
            crate::smu::CODENAME_GRANITERIDGE,
        );
        let cpu_9900x = "AMD Ryzen 9 9900X 12-Core Processor";

        let mut mismatch = CpuAdjustConfig::default_for_cpu("AMD Ryzen 7 7700X 8-Core Processor");
        mismatch.tctl_max_c = Some(87);
        mismatch.all_core_offset = Some(-15);
        assert!(CpuAdjustConfig::reset_if_foreign_cpu(
            &mut mismatch,
            cpu_9900x,
            &smu_2x6.cpu_dir
        ));
        assert_eq!(mismatch, CpuAdjustConfig::default_for_cpu(cpu_9900x));

        let mut legacy_incompat = CpuAdjustConfig::default();
        legacy_incompat.tctl_max_c = Some(87);
        legacy_incompat.core_offsets = vec![-15, -21, -20, -21, -12, -21, -12, -16];
        assert!(CpuAdjustConfig::reset_if_foreign_cpu(
            &mut legacy_incompat,
            cpu_9900x,
            &smu_2x6.cpu_dir
        ));
        assert_eq!(legacy_incompat, CpuAdjustConfig::default_for_cpu(cpu_9900x));

        let mut legacy_compat = CpuAdjustConfig::default();
        legacy_compat.tctl_max_c = Some(88);
        legacy_compat.all_core_offset = Some(-10);
        assert!(!CpuAdjustConfig::reset_if_foreign_cpu(
            &mut legacy_compat,
            cpu_9900x,
            &smu_2x6.cpu_dir
        ));
        assert_eq!(legacy_compat.cpu_model.as_deref(), Some(cpu_9900x));
        assert_eq!(legacy_compat.tctl_max_c, Some(88));
        assert_eq!(legacy_compat.all_core_offset, Some(-10));
    }

    #[test]
    fn test_config_permission_hint_all_four_cases() {
        use std::path::PathBuf;

        let dir = std::env::temp_dir().join(format!(
            "cpu_adjust_test_perm_hints_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _clean = TempDir(dir.clone());

        let cfg_path = Path::new("/etc/cpu-adjust/config.toml");
        let group_path = dir.join("group");
        let passwd_path = dir.join("passwd");
        let status_path = dir.join("status");

        #[cfg(unix)]
        let test_uid = unsafe { getuid() };
        #[cfg(not(unix))]
        let test_uid = 1000;

        // Case 1: The group doesn't exist ->
        // "Permission denied writing <path>. Run: sudo ./scripts/install.sh"
        fs::write(
            &group_path,
            "root:x:0:\nusers:x:100:\nwheel:x:10:testuser\n",
        )
        .unwrap();
        fs::write(
            &passwd_path,
            format!(
                "testuser:x:{}:1000:Test User:/home/testuser:/bin/bash\n",
                test_uid
            ),
        )
        .unwrap();
        fs::write(
            &status_path,
            "Gid:\t1000\t1000\t1000\t1000\nGroups:\t1000 4 24\n",
        )
        .unwrap();

        let hint1 = config_permission_hint_from(&cfg_path, &group_path, &passwd_path, &status_path);
        assert_eq!(
            hint1,
            "Permission denied writing /etc/cpu-adjust/config.toml. Run: sudo ./scripts/install.sh"
        );
        let banner1 = gui_permission_banner_from_hint(&hint1);
        assert_eq!(banner1, hint1);

        // Case 2: The user isn't a member (not in the member list and primary gid != group gid) ->
        // "Permission denied writing <path>. Add yourself: sudo usermod -aG cpu-adjust <user>, then log out and back in."
        fs::write(&group_path, "root:x:0:\ncpu-adjust:x:998:alice,bob\n").unwrap();
        let hint2 = config_permission_hint_from(&cfg_path, &group_path, &passwd_path, &status_path);
        assert_eq!(
            hint2,
            "Permission denied writing /etc/cpu-adjust/config.toml. Add yourself: sudo usermod -aG cpu-adjust testuser, then log out and back in."
        );
        let banner2 = gui_permission_banner_from_hint(&hint2);
        assert_eq!(banner2, hint2);

        // Case 3: The user is a member in /etc/group but the process doesn't have the gid ->
        // "You're in the 'cpu-adjust' group, but this session started before you were added. Log out and back in (or restart the app with: sg cpu-adjust -c 'cpu-adjust gui')."
        fs::write(
            &group_path,
            "root:x:0:\ncpu-adjust:x:998:alice,testuser,bob\n",
        )
        .unwrap();
        // status_path still has only Gid 1000 and Groups 1000 4 24 (998 is missing)
        let hint3 = config_permission_hint_from(&cfg_path, &group_path, &passwd_path, &status_path);
        assert_eq!(
            hint3,
            "You're in the 'cpu-adjust' group, but this session started before you were added. Log out and back in (or restart the app with: sg cpu-adjust -c 'cpu-adjust gui')."
        );
        // The GUI banner must put "Log out and back in" first
        let banner3 = gui_permission_banner_from_hint(&hint3);
        assert_eq!(
            banner3,
            "Log out and back in (or restart the app with: sg cpu-adjust -c 'cpu-adjust gui'). You're in the 'cpu-adjust' group, but this session started before you were added."
        );
        assert!(banner3.starts_with("Log out and back in"));

        // Case 3b: User is a member via primary gid in /etc/passwd but process lacks the gid
        fs::write(&group_path, "root:x:0:\ncpu-adjust:x:998:\n").unwrap();
        fs::write(
            &passwd_path,
            format!(
                "testuser:x:{}:998:Test User:/home/testuser:/bin/bash\n",
                test_uid
            ),
        )
        .unwrap();
        let hint3b =
            config_permission_hint_from(&cfg_path, &group_path, &passwd_path, &status_path);
        assert_eq!(
            hint3b,
            "You're in the 'cpu-adjust' group, but this session started before you were added. Log out and back in (or restart the app with: sg cpu-adjust -c 'cpu-adjust gui')."
        );

        // Case 4: The process does have the gid ->
        // "Permission denied writing <path>: check the file is root:cpu-adjust mode 0660 (re-run sudo ./scripts/install.sh)."
        fs::write(
            &status_path,
            "Gid:\t1000\t1000\t1000\t1000\nGroups:\t1000 4 24 998\n",
        )
        .unwrap();
        let hint4 = config_permission_hint_from(&cfg_path, &group_path, &passwd_path, &status_path);
        assert_eq!(
            hint4,
            "Permission denied writing /etc/cpu-adjust/config.toml: check the file is root:cpu-adjust mode 0660 (re-run sudo ./scripts/install.sh)."
        );
        let banner4 = gui_permission_banner_from_hint(&hint4);
        assert_eq!(banner4, hint4);

        // Case 4b: Process has the gid as its primary Gid in status
        fs::write(
            &status_path,
            "Gid:\t998\t998\t998\t998\nGroups:\t1000 4 24\n",
        )
        .unwrap();
        let hint4b =
            config_permission_hint_from(&cfg_path, &group_path, &passwd_path, &status_path);
        assert_eq!(
            hint4b,
            "Permission denied writing /etc/cpu-adjust/config.toml: check the file is root:cpu-adjust mode 0660 (re-run sudo ./scripts/install.sh)."
        );

        // Fallback: missing / unreadable files never panic
        let non_existent = dir.join("does_not_exist");
        let fallback =
            config_permission_hint_from(&cfg_path, &non_existent, &non_existent, &non_existent);
        assert_eq!(
            fallback,
            "Permission denied writing /etc/cpu-adjust/config.toml. Run: sudo ./scripts/install.sh"
        );

        // Testing with explicit UID helper directly
        let hint_explicit = config_permission_hint_with_uid(
            &cfg_path,
            &group_path,
            &passwd_path,
            &status_path,
            99999,
        );
        assert!(
            hint_explicit.contains("Permission denied writing")
                || hint_explicit.contains("cpu-adjust")
        );
    }
}
