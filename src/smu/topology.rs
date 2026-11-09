use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::MAX_RYZEN_CORES;

pub const DEFAULT_CPU_SYSFS_ROOT: &str = "/sys/devices/system/cpu";
pub const DEFAULT_PROC_CPUINFO_PATH: &str = "/proc/cpuinfo";
pub const DEFAULT_DMI_SYSFS_DIR: &str = "/sys/devices/virtual/dmi/id";

extern "C" {
    fn geteuid() -> u32;
}

/// Returns true if the current process is running with effective UID 0 (root).
pub fn is_effective_root() -> bool {
    unsafe { geteuid() == 0 }
}

#[derive(Debug, Clone)]
struct PhysicalCoreEntry {
    ccd_id: u32,
    core_in_ccd: u32,
    rep_cpu_num: u32,
    rep_cpu_dir: PathBuf,
}

/// Discovers physical cores under `cpu_root` (`cpu0`, `cpu1`, ...), deduplicating SMT sibling threads
/// and returning them ordered by `(ccd_id, core_in_ccd)`.
fn discover_physical_cores(cpu_root: &Path) -> Vec<PhysicalCoreEntry> {
    let mut by_phys: BTreeMap<(u32, u32, u32), PhysicalCoreEntry> = BTreeMap::new();

    if let Ok(entries) = fs::read_dir(cpu_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            let Some(rest) = s.strip_prefix("cpu") else {
                continue;
            };
            if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let Ok(cpu_num) = rest.parse::<u32>() else {
                continue;
            };
            let cpu_dir = entry.path();
            let topo = cpu_dir.join("topology");
            let Ok(cid_str) = fs::read_to_string(topo.join("core_id")) else {
                continue;
            };
            let Ok(raw_core_id) = cid_str.trim().parse::<u32>() else {
                continue;
            };
            let pkg_id = fs::read_to_string(topo.join("physical_package_id"))
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0);
            let l3_id = fs::read_to_string(cpu_dir.join("cache/index3/id"))
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok());

            let (ccd_id, core_in_ccd) = match l3_id {
                Some(ccd) => (ccd, raw_core_id % 8),
                None => (raw_core_id / 8, raw_core_id % 8),
            };

            let key = (pkg_id, ccd_id, core_in_ccd);
            match by_phys.get_mut(&key) {
                Some(existing) => {
                    if cpu_num < existing.rep_cpu_num {
                        existing.rep_cpu_num = cpu_num;
                        existing.rep_cpu_dir = cpu_dir;
                    }
                }
                None => {
                    by_phys.insert(
                        key,
                        PhysicalCoreEntry {
                            ccd_id,
                            core_in_ccd,
                            rep_cpu_num: cpu_num,
                            rep_cpu_dir: cpu_dir,
                        },
                    );
                }
            }
        }
    }

    by_phys
        .into_values()
        .take(MAX_RYZEN_CORES)
        .collect::<Vec<_>>()
}

/// Detects the number of physical CPU cores from `cpu_root` (`cpu*/topology/core_id`),
/// capped to `1..=MAX_RYZEN_CORES`.
pub fn detect_num_cores_from(cpu_root: &Path) -> usize {
    let cores = discover_physical_cores(cpu_root);
    if !cores.is_empty() {
        return cores.len().min(MAX_RYZEN_CORES);
    }
    // Fallback if topology/core_id is absent: count cpuN directories that have cpufreq
    let mut cpufreq_dirs = 0usize;
    if let Ok(entries) = fs::read_dir(cpu_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            if let Some(rest) = s.strip_prefix("cpu") {
                if !rest.is_empty()
                    && rest.chars().all(|c| c.is_ascii_digit())
                    && entry.path().join("cpufreq").exists()
                {
                    cpufreq_dirs += 1;
                }
            }
        }
    }
    if cpufreq_dirs > 0 {
        cpufreq_dirs.min(MAX_RYZEN_CORES)
    } else {
        8
    }
}

/// Dynamically detects the number of physical CPU cores from `/sys/devices/system/cpu`.
pub fn detect_num_cores() -> usize {
    detect_num_cores_from(Path::new(DEFAULT_CPU_SYSFS_ROOT))
}

/// Validates that the CPU topology under `cpu_root` has an unambiguous per-core SMU Curve Optimizer mapping.
///
/// Because Linux sysfs numbers enabled cores sequentially per CCX and `ryzen_smu` does not expose
/// the SMN core-disable fuse map on Raphael, per-core CO addressing `(ccd, core_in_ccd)` is only
/// guaranteed to match logical core numbering when every active CCD has all 8 physical cores (`0..=7`) enabled.
/// On 6-core-per-CCD parts (e.g. 7600/X, 7900/X/X3D), this function refuses per-core CO with a clear error.
pub fn validate_per_core_co_topology_from(cpu_root: &Path) -> Result<Vec<(u8, u8)>, String> {
    let cores = discover_physical_cores(cpu_root);
    if cores.is_empty() {
        return Err(format!(
            "Refusing per-core Curve Optimizer access: no CPU topology entries found under {}",
            cpu_root.display()
        ));
    }

    let mut by_ccd: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for c in &cores {
        by_ccd.entry(c.ccd_id).or_default().insert(c.core_in_ccd);
    }

    let num_ccds = by_ccd.len();
    if num_ccds == 0 || num_ccds > 2 {
        return Err(format!(
            "Refusing per-core Curve Optimizer access: unsupported CCD count {} (expected 1 or 2 CCDs)",
            num_ccds
        ));
    }

    for (&ccd_id, core_set) in &by_ccd {
        let expected: BTreeSet<u32> = (0..8).collect();
        if ccd_id >= 2 || *core_set != expected {
            return Err(format!(
                "Refusing per-core Curve Optimizer access: CCD {} has {} enabled physical cores ({:?}) instead of all 8 cores (0..=7). \
Per-core SMU addressing is ambiguous on partially fused CCDs without fuse-map telemetry; use all-core Curve Optimizer instead.",
                ccd_id,
                core_set.len(),
                core_set
            ));
        }
    }

    let mapping = cores
        .into_iter()
        .map(|c| (c.ccd_id as u8, c.core_in_ccd as u8))
        .collect();
    Ok(mapping)
}

/// Validates that `cfg` is compatible with the CPU topology under `cpu_root`.
/// - On 8-core-per-CCD parts, `core_offsets.len()` and all `sparse_core_offsets` indices must not exceed
///   the physical core count.
/// - On 6-core-per-CCD parts, `sparse_core_offsets` must be empty, any `core_offsets` array must be
///   either empty or of length `detect_num_cores_from(cpu_root)`, and `cfg.uniform_effective_core_offset(num_cores)`
///   must succeed so every core resolves to the exact same uniform offset.
pub fn validate_config_topology(
    cfg: &crate::config::CpuAdjustConfig,
    cpu_root: &Path,
) -> Result<(), String> {
    let num_cores = detect_num_cores_from(cpu_root);
    if !cfg.sparse_core_offsets.is_empty() {
        let mapping = validate_per_core_co_topology_from(cpu_root)?;
        for &idx in cfg.sparse_core_offsets.keys() {
            if idx >= mapping.len() {
                return Err(format!(
                    "Refusing sparse Curve Optimizer key 'core_{}': index exceeds detected physical core count ({})",
                    idx,
                    mapping.len()
                ));
            }
        }
    }
    if !cfg.core_offsets.is_empty() {
        let first = cfg.core_offsets[0];
        let is_uniform = cfg.core_offsets.iter().all(|&m| m == first);
        match validate_per_core_co_topology_from(cpu_root) {
            Ok(mapping) => {
                if cfg.core_offsets.len() > mapping.len() {
                    return Err(format!(
                        "Refusing core_offsets of length {}: exceeds detected physical core count ({})",
                        cfg.core_offsets.len(),
                        mapping.len()
                    ));
                }
            }
            Err(topo_err) => {
                if !is_uniform || !cfg.sparse_core_offsets.is_empty() {
                    return Err(topo_err);
                }
                if cfg.core_offsets.len() != num_cores {
                    return Err(format!(
                        "Refusing uniform core_offsets of length {} on {}-core CPU with partially fused CCDs: \
length must equal the physical core count ({}) or use 'all_core_offset = {}' instead",
                        cfg.core_offsets.len(),
                        num_cores,
                        num_cores,
                        first
                    ));
                }
                if cfg.uniform_effective_core_offset(num_cores).is_err() {
                    return Err(topo_err);
                }
            }
        }
    }
    Ok(())
}

/// Detects the CPU model name from a `cpuinfo`-formatted file.
pub fn detect_cpu_model_name_from(cpuinfo_path: &Path, num_cores: usize) -> String {
    if let Ok(cpuinfo) = fs::read_to_string(cpuinfo_path) {
        for line in cpuinfo.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim() == "model name" {
                    let model = v.trim();
                    if !model.is_empty() {
                        return model.to_string();
                    }
                }
            }
        }
    }
    format!("AMD Ryzen 7000 Series ({}C)", num_cores)
}

/// Detects the motherboard vendor and model from a DMI sysfs directory.
pub fn detect_board_name_from(dmi_dir: &Path) -> String {
    let vendor = fs::read_to_string(dmi_dir.join("board_vendor"))
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let board = fs::read_to_string(dmi_dir.join("board_name"))
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !board.is_empty() {
        if !vendor.is_empty() && !board.starts_with(&vendor) {
            return format!("{} {}", vendor, board);
        }
        return board;
    }
    "AMD AM5 Platform".to_string()
}

/// Per-core topology and CPPC ranking info from Linux sysfs
#[derive(Debug, Clone)]
pub struct CoreTopology {
    pub core_id: usize,
    pub threads: String,
    pub cppc_ranking: u32,
    pub cur_freq_mhz: Option<u32>,
}

/// Returns `(tier_badge, recommended_co_range)` for a given CPPC preferred core ranking on Raphael.
pub fn cppc_tier_info(ranking: u32) -> (&'static str, &'static str) {
    match ranking {
        196..=255 => ("Gold #1 (Primary Boost)", "-5 to -12"),
        190..=195 => ("Silver #3 (Secondary Boost)", "-10 to -15"),
        180..=189 => ("Mid-Tier Boost", "-12 to -18"),
        170..=179 => ("Lower-Tier Boost", "-15 to -20"),
        _ => ("Base Tier", "-15 to -20"),
    }
}

/// Reads per-core CPPC preferred core rankings and topology from `cpu_root`.
pub fn read_core_topologies_from(cpu_root: &Path) -> Vec<CoreTopology> {
    let discovered = discover_physical_cores(cpu_root);
    if !discovered.is_empty() {
        let num_cores = discovered.len();
        return discovered
            .into_iter()
            .enumerate()
            .map(|(logical_idx, entry)| {
                let cpu_dir = &entry.rep_cpu_dir;
                let threads = fs::read_to_string(cpu_dir.join("topology/thread_siblings_list"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|_| format!("{},{}", logical_idx, logical_idx + num_cores));

                let cppc_ranking = fs::read_to_string(cpu_dir.join("acpi_cppc/highest_perf"))
                    .or_else(|_| {
                        fs::read_to_string(cpu_dir.join("cpufreq/amd_pstate_prefcore_ranking"))
                    })
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .unwrap_or(0);

                let cur_freq_mhz = fs::read_to_string(cpu_dir.join("cpufreq/scaling_cur_freq"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .map(|khz| khz / 1000);

                CoreTopology {
                    core_id: logical_idx,
                    threads,
                    cppc_ranking,
                    cur_freq_mhz,
                }
            })
            .collect();
    }

    let num_cores = detect_num_cores_from(cpu_root);
    let mut cores = Vec::with_capacity(num_cores);
    for core_id in 0..num_cores {
        let cpu_dir = cpu_root.join(format!("cpu{}", core_id));
        let threads = fs::read_to_string(cpu_dir.join("topology/thread_siblings_list"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| format!("{},{}", core_id, core_id + num_cores));

        let cppc_ranking = fs::read_to_string(cpu_dir.join("acpi_cppc/highest_perf"))
            .or_else(|_| fs::read_to_string(cpu_dir.join("cpufreq/amd_pstate_prefcore_ranking")))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);

        let cur_freq_mhz = fs::read_to_string(cpu_dir.join("cpufreq/scaling_cur_freq"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|khz| khz / 1000);

        cores.push(CoreTopology {
            core_id,
            threads,
            cppc_ranking,
            cur_freq_mhz,
        });
    }
    cores
}
