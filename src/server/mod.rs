pub mod protocol;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use protocol::{json_escape, parse_kv_to_snapshot, snapshot_to_json, snapshot_to_kv};

use crate::config::{ConfigLoadError, CpuAdjustConfig};
use crate::smu::{
    apply_config, apply_config_with_baseline, cppc_tier_info, detect_num_cores,
    read_amd_pstate_telemetry_from, read_board_telemetry_from, read_core_topologies_from,
    read_igpu_telemetry_from, validate_config_topology, validate_per_core_co_topology_from,
    AmdPstateTelemetry, BoardTelemetry, BootBaseline, IgpuTelemetry, PmTableTelemetry, RyzenSmu,
    SmuAdvancedTelemetry, SmuInfo, DEFAULT_TCTL_MAX_C, MAX_RYZEN_CORES,
};

pub const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:11988";
pub const MAX_HISTORY_POINTS: usize = 120;
pub const MAX_HTTP_REQUEST_BYTES: usize = 8192;
pub const MAX_HTTP_RESPONSE_BYTES: u64 = 256 * 1024;
pub const MAX_CONCURRENT_HTTP_CLIENTS: usize = 16;

pub fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .and_then(|m| m.modified().ok())
}

pub fn mtime_to_ms(mtime: Option<SystemTime>) -> u64 {
    mtime
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn file_mtime_ms(path: &Path) -> u64 {
    mtime_to_ms(file_mtime(path))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Compares two filesystem paths, canonicalizing if both exist so symlinked or relative paths match.
pub fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Outcome of reconciling a loaded configuration file against the currently loaded CPU.
#[derive(Debug, Clone)]
pub struct CpuReconcileOutcome {
    pub config: CpuAdjustConfig,
    pub mtime: Option<SystemTime>,
    pub was_reset: bool,
    pub notice: Option<String>,
}

/// Reconciles `cfg` against `smu.cpu_model_name()`:
/// - If `cfg.cpu_model` is `Some(saved)` and differs from the loaded CPU, resets `config_path` to
///   pure BIOS defaults stamped for the loaded CPU.
/// - If `cfg.cpu_model` is `None` (legacy config) and fails `validate_config_topology`, resets
///   `config_path` to pure BIOS defaults stamped for the loaded CPU.
/// - Otherwise stamps `cpu_model` if missing (best-effort) and preserves `cfg`.
pub fn reconcile_config_for_cpu(
    smu: &RyzenSmu,
    config_path: &Path,
    mut cfg: CpuAdjustConfig,
) -> CpuReconcileOutcome {
    let current_cpu = smu.cpu_model_name();
    if let Some(ref saved) = cfg.cpu_model {
        if saved != &current_cpu {
            let reset_cfg = CpuAdjustConfig::default_for_cpu(&current_cpu);
            if let Err(e) = CpuAdjustConfig::overwrite_file_forced(config_path, |c| {
                *c = reset_cfg.clone();
                Ok(())
            }) {
                eprintln!(
                    "[cpu-adjust] Warning: failed to reset {} after CPU change: {}",
                    config_path.display(),
                    e
                );
            }
            let notice = format!(
                "New CPU detected (config was for '{}', loaded CPU is '{}'); reset {} to BIOS defaults",
                saved,
                current_cpu,
                config_path.display()
            );
            eprintln!("[cpu-adjust] {}", notice);
            return CpuReconcileOutcome {
                config: reset_cfg,
                mtime: file_mtime(config_path),
                was_reset: true,
                notice: Some(notice),
            };
        }
        return CpuReconcileOutcome {
            config: cfg,
            mtime: file_mtime(config_path),
            was_reset: false,
            notice: None,
        };
    }

    if let Err(topo_err) = validate_config_topology(&cfg, &smu.cpu_dir) {
        let reset_cfg = CpuAdjustConfig::default_for_cpu(&current_cpu);
        if let Err(e) = CpuAdjustConfig::overwrite_file_forced(config_path, |c| {
            *c = reset_cfg.clone();
            Ok(())
        }) {
            eprintln!(
                "[cpu-adjust] Warning: failed to reset {} after CPU change: {}",
                config_path.display(),
                e
            );
        }
        let notice = format!(
            "New CPU detected (legacy config incompatible with '{}': {}); reset {} to BIOS defaults",
            current_cpu,
            topo_err,
            config_path.display()
        );
        eprintln!("[cpu-adjust] {}", notice);
        return CpuReconcileOutcome {
            config: reset_cfg,
            mtime: file_mtime(config_path),
            was_reset: true,
            notice: Some(notice),
        };
    }

    cfg.cpu_model = Some(current_cpu.clone());
    let _ = CpuAdjustConfig::update_file(config_path, |c| {
        c.cpu_model = Some(current_cpu.clone());
        Ok(())
    });
    CpuReconcileOutcome {
        config: cfg,
        mtime: file_mtime(config_path),
        was_reset: false,
        notice: None,
    }
}

/// Validates that `addr` parses as a `SocketAddr` whose IP is strictly `127.0.0.1` or `::1`.
/// Refuses all other addresses (including `127.0.0.2`, `0.0.0.0`, LAN IPs, etc.) so it agrees with the `Host` allowlist.
pub fn validate_loopback_bind_addr(addr: &str) -> Result<SocketAddr, String> {
    let sock_addr: SocketAddr = addr.parse().map_err(|e| {
        format!(
            "Invalid bind address '{}': expected 127.0.0.1:<port> or [::1]:<port>: {}",
            addr, e
        )
    })?;
    let is_strict_localhost = match sock_addr.ip() {
        IpAddr::V4(v4) => v4 == Ipv4Addr::LOCALHOST,
        IpAddr::V6(v6) => v6 == Ipv6Addr::LOCALHOST,
    };
    if !is_strict_localhost {
        return Err(format!(
            "Refusing to bind HTTP server to non-localhost address '{}' (only 127.0.0.1 or ::1 are allowed)",
            sock_addr
        ));
    }
    Ok(sock_addr)
}

/// Result of checking the UID of the process holding the server socket in `/proc/net/tcp` (or `tcp6`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerUidCheck {
    RootOwned,
    NonRootOwned { port: u16, uid: u32 },
    NotFound,
}

fn ipv4_to_proc_hex(ip: Ipv4Addr) -> String {
    format!("{:08X}", u32::from_ne_bytes(ip.octets()))
}

fn ipv6_to_proc_hex(ip: Ipv6Addr) -> String {
    let octets = ip.octets();
    let w0 = u32::from_ne_bytes([octets[0], octets[1], octets[2], octets[3]]);
    let w1 = u32::from_ne_bytes([octets[4], octets[5], octets[6], octets[7]]);
    let w2 = u32::from_ne_bytes([octets[8], octets[9], octets[10], octets[11]]);
    let w3 = u32::from_ne_bytes([octets[12], octets[13], octets[14], octets[15]]);
    format!("{:08X}{:08X}{:08X}{:08X}", w0, w1, w2, w3)
}

/// Post-connect UID verification (Design Decision 5):
/// After connecting to the daemon, finds the server-side `ESTABLISHED` (`01`) row in
/// `proc_root/net/tcp` (or `tcp6`) whose `local_address` equals `server_peer` and whose
/// `rem_address` equals `client_local` (`getsockname`), and requires `uid == 0`.
/// Never cross-checks `[::1]` when connected to `127.0.0.1`, preventing an unprivileged
/// `[::1]:11988` listener from poisoning an IPv4 `127.0.0.1:11988` daemon.
pub fn verify_connected_peer_uid_from_proc(
    proc_root: &Path,
    client_local: SocketAddr,
    server_peer: SocketAddr,
) -> ListenerUidCheck {
    let port = server_peer.port();
    let srv_port_hex = format!("{:04X}", port);
    let cli_port_hex = format!("{:04X}", client_local.port());

    let search_established =
        |path: PathBuf, srv_ip_hex: &str, cli_ip_hex: &str| -> Option<ListenerUidCheck> {
            let Ok(content) = std::fs::read_to_string(path) else {
                return None;
            };
            let expected_local = format!("{}:{}", srv_ip_hex, srv_port_hex);
            let expected_rem = format!("{}:{}", cli_ip_hex, cli_port_hex);
            let mut found_root = false;
            for line in content.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 8 {
                    continue;
                }
                let local_addr = cols[1];
                let rem_addr = cols[2];
                let state = cols[3];
                if state != "01" {
                    continue;
                }
                if !local_addr.eq_ignore_ascii_case(&expected_local)
                    || !rem_addr.eq_ignore_ascii_case(&expected_rem)
                {
                    continue;
                }
                if let Ok(uid) = cols[7].parse::<u32>() {
                    if uid != 0 {
                        return Some(ListenerUidCheck::NonRootOwned { port, uid });
                    }
                    found_root = true;
                }
            }
            if found_root {
                Some(ListenerUidCheck::RootOwned)
            } else {
                None
            }
        };

    match (server_peer.ip(), client_local.ip()) {
        (IpAddr::V4(srv_v4), IpAddr::V4(cli_v4)) => {
            let srv_hex = ipv4_to_proc_hex(srv_v4);
            let cli_hex = ipv4_to_proc_hex(cli_v4);
            if let Some(res) = search_established(proc_root.join("net/tcp"), &srv_hex, &cli_hex) {
                return res;
            }
            let srv_mapped = format!("0000000000000000FFFF0000{}", srv_hex);
            let cli_mapped = format!("0000000000000000FFFF0000{}", cli_hex);
            if let Some(res) =
                search_established(proc_root.join("net/tcp6"), &srv_mapped, &cli_mapped)
            {
                return res;
            }
        }
        (IpAddr::V6(srv_v6), IpAddr::V6(cli_v6)) => {
            let srv_hex = ipv6_to_proc_hex(srv_v6);
            let cli_hex = ipv6_to_proc_hex(cli_v6);
            if let Some(res) = search_established(proc_root.join("net/tcp6"), &srv_hex, &cli_hex) {
                return res;
            }
        }
        _ => {}
    }

    // For synthetic test fixtures (where `proc_root != /proc` and the static fake file does not
    // know the kernel-assigned ephemeral client port prior to `connect()`), fall back to checking
    // the exact address family of `server_peer` (never cross-checking IPv6 `::1` for IPv4 `127.0.0.1`).
    if proc_root != Path::new("/proc") {
        return verify_listener_uid_from_proc(proc_root, &server_peer.to_string());
    }

    ListenerUidCheck::NotFound
}

/// Checks the UID of the socket for `addr` (`127.0.0.1:<port>` or `[::1]:<port>`) in the matching
/// protocol table (`proc_root/net/tcp` for IPv4, `proc_root/net/tcp6` for IPv6) without allowing
/// an unprivileged `[::1]:<port>` listener to poison an IPv4 `127.0.0.1:<port>` check.
pub fn verify_listener_uid_from_proc(proc_root: &Path, addr: &str) -> ListenerUidCheck {
    let parsed_sa = addr.parse::<SocketAddr>().ok();
    let port = parsed_sa
        .map(|sa| sa.port())
        .or_else(|| {
            addr.rsplit_once(':')
                .and_then(|(_, p)| p.parse::<u16>().ok())
        })
        .unwrap_or(11988);
    let port_hex = format!("{:04X}", port);
    let mut found_root = false;

    let check_table =
        |path: PathBuf, allowed_ip_hexes: &[&str], found_root: &mut bool| -> Option<u32> {
            let Ok(content) = std::fs::read_to_string(path) else {
                return None;
            };
            for line in content.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 8 {
                    continue;
                }
                let local_addr = cols[1];
                let state = cols[3];
                if state != "01" && state != "0A" {
                    continue;
                }
                let Some((ip_hex, p_hex)) = local_addr.split_once(':') else {
                    continue;
                };
                if !p_hex.eq_ignore_ascii_case(&port_hex) {
                    continue;
                }
                if !allowed_ip_hexes
                    .iter()
                    .any(|allowed| ip_hex.eq_ignore_ascii_case(allowed))
                {
                    continue;
                }
                if let Ok(uid) = cols[7].parse::<u32>() {
                    if uid != 0 {
                        return Some(uid);
                    }
                    *found_root = true;
                }
            }
            None
        };

    let is_ipv6_target = matches!(parsed_sa, Some(SocketAddr::V6(_))) || addr.starts_with('[');

    if !is_ipv6_target {
        if let Some(non_root_uid) = check_table(
            proc_root.join("net/tcp"),
            &["0100007F", "00000000"],
            &mut found_root,
        ) {
            return ListenerUidCheck::NonRootOwned {
                port,
                uid: non_root_uid,
            };
        }
    } else if let Some(non_root_uid) = check_table(
        proc_root.join("net/tcp6"),
        &[
            "00000000000000000000000001000000",
            "00000000000000000000000000000000",
        ],
        &mut found_root,
    ) {
        return ListenerUidCheck::NonRootOwned {
            port,
            uid: non_root_uid,
        };
    }

    if found_root {
        ListenerUidCheck::RootOwned
    } else {
        ListenerUidCheck::NotFound
    }
}

/// Validates that an incoming HTTP request comes from a loopback peer, carries an exact localhost `Host` header,
/// and (if `Origin` is present) carries an exact `http://` localhost `Origin` header.
pub fn is_trusted_request(
    peer_ip: IpAddr,
    server_port: u16,
    host: Option<&str>,
    origin: Option<&str>,
) -> Result<(), String> {
    if !peer_ip.is_loopback() {
        return Err(format!(
            "Forbidden: peer address {} is not loopback",
            peer_ip
        ));
    }

    let allowed_hosts = [
        format!("127.0.0.1:{}", server_port),
        format!("localhost:{}", server_port),
        format!("[::1]:{}", server_port),
    ];

    let Some(raw_host) = host.map(str::trim) else {
        return Err("Forbidden: missing Host header".to_string());
    };
    if !allowed_hosts.iter().any(|h| h == raw_host) {
        return Err(format!(
            "Forbidden: untrusted Host header '{}' (expected 127.0.0.1:{}, localhost:{}, or [::1]:{})",
            raw_host, server_port, server_port, server_port
        ));
    }

    if let Some(raw_origin) = origin.map(str::trim) {
        let allowed_origins = [
            format!("http://127.0.0.1:{}", server_port),
            format!("http://localhost:{}", server_port),
            format!("http://[::1]:{}", server_port),
        ];
        if !allowed_origins.iter().any(|o| o == raw_origin) {
            return Err(format!(
                "Forbidden: untrusted Origin header '{}'",
                raw_origin
            ));
        }
    }

    Ok(())
}

#[derive(Debug, Clone)]
pub struct CoreStatusSnapshot {
    pub core_id: usize,
    pub threads: String,
    pub cppc_ranking: u32,
    pub tier: &'static str,
    pub recommended_co: &'static str,
    pub cur_freq_mhz: u32,
    pub eff_freq_mhz: u32,
    pub temp_c: f32,
    pub voltage_v: f32,
    pub power_w: f32,
    pub c0_pct: f32,
    pub live_co_opt: Option<i16>,
    pub saved_co_opt: Option<i16>,
}

#[derive(Debug, Clone)]
pub struct HistoryPoint {
    pub ts_ms: u64,
    pub tctl_c: f32,
    pub tccd1_c: f32,
    pub tctl_limit_c: f32,
    pub ppt_w: f32,
    pub max_freq_mhz: u32,
    pub avg_freq_mhz: u32,
    pub vcore_v: f32,
    pub fan_rpm: u32,
}

#[derive(Debug, Clone)]
pub struct SystemSnapshot {
    pub drv_loaded: bool,
    pub cpu_name: String,
    pub board_name: String,
    pub from_daemon: bool,
    pub boot_baseline_co_available: bool,
    pub boot_baseline_limits_available: bool,
    pub config_mtime_ms: u64,
    pub applied_config_mtime_ms: u64,
    pub applied_at_ms: u64,
    pub apply_status: String,
    pub apply_errors: Vec<String>,
    pub smu_info: Option<SmuInfo>,
    pub pm_table: Option<PmTableTelemetry>,
    pub board: BoardTelemetry,
    pub smu_adv: SmuAdvancedTelemetry,
    pub pstate: AmdPstateTelemetry,
    pub igpu: IgpuTelemetry,
    pub config_path: PathBuf,
    pub config: CpuAdjustConfig,
    pub cores: Vec<CoreStatusSnapshot>,
    pub history: Vec<HistoryPoint>,
}

impl SystemSnapshot {
    /// Creates an immediate, in-memory placeholder snapshot for GUI startup before the
    /// background telemetry worker delivers its first snapshot.
    pub fn placeholder(config_path: &Path) -> Self {
        let num_cores = detect_num_cores().max(1);
        let (tier, recommended_co) = cppc_tier_info(0);
        let cores = (0..num_cores)
            .map(|idx| CoreStatusSnapshot {
                core_id: idx,
                threads: format!("{},{}", idx, idx + num_cores),
                cppc_ranking: 0,
                tier,
                recommended_co,
                cur_freq_mhz: 0,
                eff_freq_mhz: 0,
                temp_c: 0.0,
                voltage_v: 0.0,
                power_w: 0.0,
                c0_pct: 0.0,
                live_co_opt: None,
                saved_co_opt: None,
            })
            .collect();
        Self {
            drv_loaded: false,
            cpu_name: "AMD Ryzen Series".to_string(),
            board_name: "AMD AM5 Platform".to_string(),
            from_daemon: false,
            boot_baseline_co_available: false,
            boot_baseline_limits_available: false,
            config_mtime_ms: 0,
            applied_config_mtime_ms: 0,
            applied_at_ms: 0,
            apply_status: "offline".to_string(),
            apply_errors: Vec::new(),
            smu_info: None,
            pm_table: None,
            board: BoardTelemetry::default(),
            smu_adv: SmuAdvancedTelemetry {
                active: false,
                gfx_co_margin: None,
                pbo_scalar: None,
                tdc_soc_limit_a: None,
                edc_soc_limit_a: None,
                prochot_ramp_ms: None,
                fclk_mhz: None,
                uclk_mhz: None,
                mclk_mhz: None,
                vddcr_soc_v: None,
                coupled_mode: true,
            },
            pstate: AmdPstateTelemetry::default(),
            igpu: IgpuTelemetry::default(),
            config_path: config_path.to_path_buf(),
            config: CpuAdjustConfig::default(),
            cores,
            history: Vec::new(),
        }
    }

    /// Returns a human-readable apply state summary for GUI/TUI/CLI display.
    /// The first element is `"ok"`, `"error"`, `"pending"`, or `"offline"`.
    pub fn apply_state_summary(&self, current_disk_mtime_ms: u64) -> (&'static str, String) {
        let is_non_fatal_warning = |e: &str| {
            e.contains("clamped by firmware")
                || e.contains("stops managing; current value stays active until reboot")
                || e.contains("New CPU detected")
        };
        if !self.from_daemon {
            if self.apply_status == "error"
                || self.apply_errors.iter().any(|e| !is_non_fatal_warning(e))
            {
                let joined = if self.apply_errors.is_empty() {
                    "configuration error".to_string()
                } else {
                    self.apply_errors.join("; ")
                };
                return ("error", joined);
            }
            if self.apply_status == "ok" {
                if self.apply_errors.is_empty() {
                    return (
                        "ok",
                        "Applied directly as root (daemon not running)".to_string(),
                    );
                }
                return (
                    "ok",
                    format!(
                        "Applied directly as root ({})",
                        self.apply_errors.join("; ")
                    ),
                );
            }
            return (
                "offline",
                "Daemon not running — changes saved and will apply when the service starts"
                    .to_string(),
            );
        }
        // Only treat a save as "pending" when the file on disk has a non-zero mtime that the daemon
        // has not yet polled (`config_mtime_ms != current_disk_mtime_ms` and `applied_config_mtime_ms < current_disk_mtime_ms`).
        if current_disk_mtime_ms > 0
            && self.config_mtime_ms != current_disk_mtime_ms
            && self.applied_config_mtime_ms != current_disk_mtime_ms
            && self.applied_config_mtime_ms < current_disk_mtime_ms
        {
            return (
                "pending",
                "Saved to config file — waiting for daemon mtime poll (~1s)...".to_string(),
            );
        }
        if self.apply_status == "error"
            || self.apply_errors.iter().any(|e| !is_non_fatal_warning(e))
        {
            let joined = if self.apply_errors.is_empty() {
                "unknown apply error".to_string()
            } else {
                self.apply_errors.join("; ")
            };
            return ("error", format!("Daemon reported errors: {}", joined));
        }
        if current_disk_mtime_ms > 0
            && self.config_mtime_ms != current_disk_mtime_ms
            && self.applied_config_mtime_ms != current_disk_mtime_ms
        {
            return (
                "pending",
                "Saved to config file — waiting for daemon mtime poll (~1s)...".to_string(),
            );
        }
        if !self.apply_errors.is_empty() {
            return (
                "ok",
                format!("Applied by daemon (ok — {})", self.apply_errors.join("; ")),
            );
        }
        ("ok", "Applied by daemon (ok)".to_string())
    }
}

/// Post-apply read-back baseline for PM-table limits (#4).
/// Firmware may clamp a configured limit (e.g. PPT 200 W clamped to 142 W on a 105 W TDP SKU).
/// Right after a successful apply, we record the read-back PM-table values as the baseline so
/// drift checks only trigger when live values move away from the post-apply baseline, and surface
/// any firmware clamp as a status warning.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppliedLimitBaseline {
    pub tctl_limit_c: Option<f32>,
    pub ppt_limit_w: Option<f32>,
    pub tdc_limit_a: Option<f32>,
    pub edc_limit_a: Option<f32>,
    pub clamp_warnings: Vec<String>,
}

impl AppliedLimitBaseline {
    pub fn capture_from_smu(smu: &RyzenSmu, cfg: &CpuAdjustConfig) -> Self {
        let pm_opt = if smu.is_driver_loaded() {
            smu.verify().ok().and_then(|v| v.read_pm_table().ok())
        } else {
            None
        };
        Self::from_pm_table(cfg, pm_opt.as_ref())
    }

    pub fn from_pm_table(cfg: &CpuAdjustConfig, pm_opt: Option<&PmTableTelemetry>) -> Self {
        let mut base = Self::default();
        let Some(pm) = pm_opt else {
            return base;
        };
        if let Some(cfg_tctl) = cfg.tctl_max_c {
            if pm.tctl_limit_c > 0.0 {
                base.tctl_limit_c = Some(pm.tctl_limit_c);
                if (pm.tctl_limit_c.round() as i32 - cfg_tctl as i32).abs() > 1 {
                    base.clamp_warnings.push(format!(
                        "TctlMax clamped by firmware to {:.0} °C (configured {} °C)",
                        pm.tctl_limit_c.round(),
                        cfg_tctl
                    ));
                }
            }
        }
        if let Some(cfg_ppt) = cfg.ppt_limit_w {
            if pm.ppt_limit_w > 0.0 {
                base.ppt_limit_w = Some(pm.ppt_limit_w);
                if (pm.ppt_limit_w.round() as i32 - cfg_ppt as i32).abs() > 1 {
                    base.clamp_warnings.push(format!(
                        "PPT clamped by firmware to {:.0} W (configured {} W)",
                        pm.ppt_limit_w.round(),
                        cfg_ppt
                    ));
                }
            }
        }
        if let Some(cfg_tdc) = cfg.tdc_limit_a {
            if pm.tdc_limit_a > 0.0 {
                base.tdc_limit_a = Some(pm.tdc_limit_a);
                if (pm.tdc_limit_a.round() as i32 - cfg_tdc as i32).abs() > 1 {
                    base.clamp_warnings.push(format!(
                        "TDC clamped by firmware to {:.0} A (configured {} A)",
                        pm.tdc_limit_a.round(),
                        cfg_tdc
                    ));
                }
            }
        }
        if let Some(cfg_edc) = cfg.edc_limit_a {
            if pm.edc_limit_a > 0.0 {
                base.edc_limit_a = Some(pm.edc_limit_a);
                if (pm.edc_limit_a.round() as i32 - cfg_edc as i32).abs() > 1 {
                    base.clamp_warnings.push(format!(
                        "EDC clamped by firmware to {:.0} A (configured {} A)",
                        pm.edc_limit_a.round(),
                        cfg_edc
                    ));
                }
            }
        }
        base
    }

    pub fn has_drifted(&self, cfg: &CpuAdjustConfig, pm: &PmTableTelemetry) -> bool {
        if cfg.tctl_max_c.is_some() {
            if let Some(base_tctl) = self.tctl_limit_c {
                if pm.tctl_limit_c > 0.0 && (pm.tctl_limit_c - base_tctl).abs() > 1.0 {
                    return true;
                }
            }
        }
        if cfg.ppt_limit_w.is_some() {
            if let Some(base_ppt) = self.ppt_limit_w {
                if pm.ppt_limit_w > 0.0 && (pm.ppt_limit_w - base_ppt).abs() > 1.0 {
                    return true;
                }
            }
        }
        if cfg.tdc_limit_a.is_some() {
            if let Some(base_tdc) = self.tdc_limit_a {
                if pm.tdc_limit_a > 0.0 && (pm.tdc_limit_a - base_tdc).abs() > 1.0 {
                    return true;
                }
            }
        }
        if cfg.edc_limit_a.is_some() {
            if let Some(base_edc) = self.edc_limit_a {
                if pm.edc_limit_a > 0.0 && (pm.edc_limit_a - base_edc).abs() > 1.0 {
                    return true;
                }
            }
        }
        false
    }
}

fn ensure_boot_baseline(
    smu: &RyzenSmu,
    from_daemon: bool,
    boot_baseline: &mut Option<BootBaseline>,
    boot_baseline_checked: &mut bool,
) {
    if *boot_baseline_checked {
        return;
    }
    if smu.boot_baseline_path.exists() {
        *boot_baseline = BootBaseline::load_from_path(&smu.boot_baseline_path);
        *boot_baseline_checked = true;
        return;
    }
    if smu.hw_touched_path.exists() {
        *boot_baseline = None;
        *boot_baseline_checked = true;
        return;
    }
    if from_daemon && smu.is_driver_loaded() && smu.has_smu_privilege() {
        *boot_baseline = BootBaseline::ensure_before_smu_write(smu);
        *boot_baseline_checked = true;
    }
}

pub struct DaemonSharedState {
    pub smu: RyzenSmu,
    pub config_path: PathBuf,
    pub config: CpuAdjustConfig,
    pub saved_config: CpuAdjustConfig,
    pub last_disk_mtime: Option<SystemTime>,
    pub from_daemon: bool,
    pub applied_config_mtime_ms: u64,
    pub applied_at_ms: u64,
    pub apply_status: String,
    pub apply_errors: Vec<String>,
    pub config_parse_error: bool,
    pub last_driver_loaded: bool,
    pub retry_count: u32,
    pub next_retry_at_ms: u64,
    pub empty_file_since_ms: Option<u64>,
    pub last_drift_check_ms: u64,
    pub limit_baseline: AppliedLimitBaseline,
    pub boot_baseline: Option<BootBaseline>,
    pub boot_baseline_checked: bool,
    pub last_applied_config: Option<CpuAdjustConfig>,
    pub history: VecDeque<HistoryPoint>,
    pub cached_snapshot: Option<SystemSnapshot>,
}

impl DaemonSharedState {
    #[cfg(test)]
    pub fn new(smu: RyzenSmu, config_path: PathBuf, config: CpuAdjustConfig) -> Self {
        Self::new_with_mode(smu, config_path, config, true, None)
    }

    pub fn new_with_mode(
        smu: RyzenSmu,
        config_path: PathBuf,
        config: CpuAdjustConfig,
        from_daemon: bool,
        initial_config_error: Option<String>,
    ) -> Self {
        let last_disk_mtime = file_mtime(&config_path);
        Self::new_with_mtime(
            smu,
            config_path,
            config,
            last_disk_mtime,
            from_daemon,
            initial_config_error,
        )
    }

    pub fn new_with_mtime(
        smu: RyzenSmu,
        config_path: PathBuf,
        config: CpuAdjustConfig,
        last_disk_mtime: Option<SystemTime>,
        from_daemon: bool,
        initial_config_error: Option<String>,
    ) -> Self {
        let mtime_ms = mtime_to_ms(last_disk_mtime);
        let saved_config = config.clone();
        let has_cfg_err = initial_config_error.is_some();
        let (apply_status, apply_errors) = match initial_config_error {
            Some(err) => ("error".to_string(), vec![err]),
            None => (
                if from_daemon {
                    "ok".to_string()
                } else {
                    "offline".to_string()
                },
                Vec::new(),
            ),
        };
        let drv_now = smu.is_driver_loaded();
        let now = now_ms();

        // Round 5 Fix 1 (finding #1) & Round 6 Fix 1: capture boot baseline BEFORE the first apply
        // when `/run/cpu-adjust/boot_baseline` and `/run/cpu-adjust/hw_touched` do not yet exist.
        // If `hw_touched` exists without a valid `boot_baseline`, treat baseline as unavailable.
        let had_existing_baseline = smu.boot_baseline_path.exists() || smu.hw_touched_path.exists();
        let mut boot_baseline = None;
        let mut boot_baseline_checked = false;
        ensure_boot_baseline(
            &smu,
            from_daemon,
            &mut boot_baseline,
            &mut boot_baseline_checked,
        );
        let last_applied_config = if from_daemon {
            if had_existing_baseline {
                BootBaseline::load_last_applied(&smu).or_else(|| {
                    if drv_now && !has_cfg_err && config != CpuAdjustConfig::default() {
                        Some(config.clone())
                    } else {
                        None
                    }
                })
            } else if drv_now && !has_cfg_err && config != CpuAdjustConfig::default() {
                Some(config.clone())
            } else {
                None
            }
        } else {
            None
        };

        let limit_baseline = if from_daemon && !has_cfg_err {
            AppliedLimitBaseline::capture_from_smu(&smu, &config)
        } else {
            AppliedLimitBaseline::default()
        };
        Self {
            smu,
            config_path,
            config,
            saved_config,
            last_disk_mtime,
            from_daemon,
            applied_config_mtime_ms: mtime_ms,
            applied_at_ms: if from_daemon { now } else { 0 },
            apply_status,
            apply_errors,
            config_parse_error: has_cfg_err,
            last_driver_loaded: drv_now,
            retry_count: 0,
            next_retry_at_ms: 0,
            empty_file_since_ms: None,
            last_drift_check_ms: now,
            limit_baseline,
            boot_baseline,
            boot_baseline_checked,
            last_applied_config,
            history: VecDeque::with_capacity(MAX_HISTORY_POINTS),
            cached_snapshot: None,
        }
    }

    /// Applies the current `self.config` via `apply_config_with_baseline`
    /// and updates `applied_config_mtime_ms`, `applied_at_ms`, `apply_status`, and `apply_errors`.
    /// Note: driver-not-loaded, SMU errors, and verify failures are apply/transient errors (never
    /// `config_parse_error`), so they always arm the backoff retry and retry immediately when
    /// `ryzen_smu` appears.
    pub fn apply_current_config(&mut self) {
        if let Err(topo_err) = validate_config_topology(&self.config, &self.smu.cpu_dir) {
            self.applied_config_mtime_ms = mtime_to_ms(self.last_disk_mtime);
            self.applied_at_ms = now_ms();
            self.apply_status = "error".to_string();
            self.apply_errors = vec![topo_err];
            self.config_parse_error = true;
            return;
        }
        ensure_boot_baseline(
            &self.smu,
            self.from_daemon,
            &mut self.boot_baseline,
            &mut self.boot_baseline_checked,
        );
        let (res, next_applied) = apply_config_with_baseline(
            &self.smu,
            &self.config,
            self.last_applied_config.as_ref(),
            self.boot_baseline.as_ref(),
        );
        self.last_applied_config = next_applied;
        if let Some(ref applied_cfg) = self.last_applied_config {
            if self.from_daemon {
                BootBaseline::save_last_applied(&self.smu, applied_cfg);
            }
        }
        self.applied_at_ms = now_ms();
        self.last_driver_loaded = self.smu.is_driver_loaded();
        self.config_parse_error = false;
        if res.is_ok() {
            self.applied_config_mtime_ms = mtime_to_ms(self.last_disk_mtime);
            self.limit_baseline = AppliedLimitBaseline::capture_from_smu(&self.smu, &self.config);
            self.apply_status = "ok".to_string();
            let mut warnings = self.limit_baseline.clamp_warnings.clone();
            warnings.extend(res.warnings);
            self.apply_errors = warnings;
            self.retry_count = 0;
            self.next_retry_at_ms = 0;
        } else {
            self.applied_config_mtime_ms = mtime_to_ms(self.last_disk_mtime);
            self.apply_status = "error".to_string();
            self.apply_errors = res.errors;
            self.retry_count = 1;
            self.next_retry_at_ms = now_ms() + 30_000;
        }
    }

    /// Collects SMU and sysfs telemetry without performing any config reloads or applies
    /// (Design Decision 2: the single apply worker in `step_unlocked` owns all reloads/applies).
    pub fn collect_snapshot(&mut self, record_history: bool) -> SystemSnapshot {
        let drv_loaded = self.smu.is_driver_loaded();
        let verified_res = if drv_loaded {
            Some(self.smu.verify())
        } else {
            None
        };
        let verified_opt = verified_res.as_ref().and_then(|r| r.as_ref().ok());
        let smu_verify_err = verified_res
            .as_ref()
            .and_then(|r| r.as_ref().err())
            .map(|e| format!("SMU not verified: {}", e));

        let smu_info = if drv_loaded {
            self.smu.read_info().ok()
        } else {
            None
        };
        let pm_table = verified_opt.and_then(|v| v.read_pm_table().ok());
        let live_margins_opt: Option<Vec<i16>> = if drv_loaded && self.smu.has_smu_privilege() {
            verified_opt.and_then(|v| v.get_all_core_co_margins().ok())
        } else {
            None
        };

        let board = read_board_telemetry_from(&self.smu.hwmon_dir);
        let smu_adv = self.smu.read_smu_advanced_telemetry(
            verified_opt,
            self.config.tdc_soc_limit_a,
            self.config.edc_soc_limit_a,
            self.config.prochot_ramp_ms,
        );
        let pstate = read_amd_pstate_telemetry_from(&self.smu.cpu_dir);
        let igpu = read_igpu_telemetry_from(&self.smu.drm_dir, &board);
        let topologies = read_core_topologies_from(&self.smu.cpu_dir);
        let num_cores = topologies.len().max(1);

        let mut cores = Vec::with_capacity(num_cores);
        let mut max_freq_mhz = 0u32;
        let mut sum_freq_mhz = 0u32;

        for (seq_idx, topo) in topologies.into_iter().enumerate() {
            let idx = topo.core_id;
            let pm_idx = idx.min(MAX_RYZEN_CORES - 1);
            let (tier, recommended_co) = cppc_tier_info(topo.cppc_ranking);

            let pm_clk_mhz = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| (pm.core_clk_ghz[seq_idx] * 1000.0).round() as u32)
                .unwrap_or(0);
            let cur_freq_mhz = if pm_clk_mhz > 0 {
                pm_clk_mhz
            } else {
                topo.cur_freq_mhz.unwrap_or(0)
            };
            let eff_freq_mhz = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| (pm.core_eff_clk_ghz[seq_idx] * 1000.0).round() as u32)
                .unwrap_or(cur_freq_mhz);
            let temp_c = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| pm.core_temp_c[seq_idx])
                .unwrap_or_else(|| board.tccd1_c.or(board.tctl_c).unwrap_or(0.0));
            let voltage_v = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| pm.core_voltage_v[seq_idx])
                .unwrap_or_else(|| board.vcore_mv.map(|mv| mv as f32 / 1000.0).unwrap_or(0.0));
            let power_w = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| pm.core_power_w[seq_idx])
                .unwrap_or(0.0);
            let c0_pct = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| pm.core_c0_pct[seq_idx])
                .unwrap_or(0.0);
            let _ = pm_idx;

            if cur_freq_mhz > max_freq_mhz {
                max_freq_mhz = cur_freq_mhz;
            }
            sum_freq_mhz += cur_freq_mhz;

            let live_co_opt = live_margins_opt
                .as_ref()
                .and_then(|m| m.get(seq_idx).copied());
            let saved_co_opt = self.saved_config.effective_core_offset(seq_idx);

            cores.push(CoreStatusSnapshot {
                core_id: seq_idx,
                threads: topo.threads,
                cppc_ranking: topo.cppc_ranking,
                tier,
                recommended_co,
                cur_freq_mhz,
                eff_freq_mhz,
                temp_c,
                voltage_v,
                power_w,
                c0_pct,
                live_co_opt,
                saved_co_opt,
            });
        }

        let avg_freq_mhz = sum_freq_mhz / (num_cores as u32);
        let tctl_c = board
            .tctl_c
            .or_else(|| pm_table.as_ref().map(|p| p.tctl_value_c))
            .unwrap_or(0.0);
        let tccd1_c = board.tccd1_c.unwrap_or(tctl_c);
        let tctl_limit_c = pm_table
            .as_ref()
            .map(|p| p.tctl_limit_c)
            .filter(|&v| v > 0.0)
            .or_else(|| self.config.tctl_max_c.map(|v| v as f32))
            .unwrap_or(DEFAULT_TCTL_MAX_C as f32);
        let ppt_w = pm_table
            .as_ref()
            .map(|p| p.ppt_value_w)
            .or(board.igpu_power_w)
            .unwrap_or(0.0);
        let vcore_v = pm_table
            .as_ref()
            .map(|p| p.vddcr_cpu_v)
            .filter(|&v| v > 0.1)
            .or_else(|| board.vcore_mv.map(|mv| mv as f32 / 1000.0))
            .unwrap_or(0.0);
        let primary_fan_rpm = board.fans_rpm.first().map(|(_, rpm)| *rpm).unwrap_or(0);

        if record_history {
            let ts_ms = now_ms();
            if self.history.len() >= MAX_HISTORY_POINTS {
                self.history.pop_front();
            }
            self.history.push_back(HistoryPoint {
                ts_ms,
                tctl_c,
                tccd1_c,
                tctl_limit_c,
                ppt_w,
                max_freq_mhz,
                avg_freq_mhz,
                vcore_v,
                fan_rpm: primary_fan_rpm,
            });
        }

        let mut apply_errors = self.apply_errors.clone();
        if let Some(verr) = smu_verify_err {
            if !apply_errors.iter().any(|e| {
                e.contains("SMU not verified") || e.contains("Unsafe to send SMU commands")
            }) {
                apply_errors.push(verr);
            }
        }

        ensure_boot_baseline(
            &self.smu,
            self.from_daemon,
            &mut self.boot_baseline,
            &mut self.boot_baseline_checked,
        );
        let boot_baseline_co_available = self
            .boot_baseline
            .as_ref()
            .and_then(|b| b.core_margins.as_ref())
            .is_some();
        let boot_baseline_limits_available = self
            .boot_baseline
            .as_ref()
            .map(|b| {
                b.tctl_limit_c.is_some()
                    || b.ppt_limit_w.is_some()
                    || b.tdc_limit_a.is_some()
                    || b.edc_limit_a.is_some()
            })
            .unwrap_or(false);

        let snap = SystemSnapshot {
            drv_loaded,
            cpu_name: self.smu.cpu_model_name(),
            board_name: self.smu.board_name(),
            from_daemon: self.from_daemon,
            boot_baseline_co_available,
            boot_baseline_limits_available,
            config_mtime_ms: mtime_to_ms(self.last_disk_mtime),
            applied_config_mtime_ms: self.applied_config_mtime_ms,
            applied_at_ms: self.applied_at_ms,
            apply_status: self.apply_status.clone(),
            apply_errors,
            smu_info,
            pm_table,
            board,
            smu_adv,
            pstate,
            igpu,
            config_path: self.config_path.clone(),
            config: self.config.clone(),
            cores,
            history: self.history.iter().cloned().collect(),
        };
        self.cached_snapshot = Some(snap.clone());
        snap
    }

    /// Single apply worker + telemetry step (Design Decisions 1, 2, 4, 6):
    /// Performs disk config watching (`O_NOFOLLOW | O_NONBLOCK`, opportunistic `LOCK_SH`,
    /// pre/post `fstat` consistency check), separates config errors from transient/apply errors,
    /// handles hardware retry and periodic drift correction, and collects SMU/sysfs telemetry
    /// without holding the `Mutex<DaemonSharedState>` lock during slow I/O.
    pub fn step_unlocked(
        state: &Arc<Mutex<DaemonSharedState>>,
        record_history: bool,
    ) -> SystemSnapshot {
        let (
            smu,
            config_path,
            mut config,
            mut saved_config,
            mut last_disk_mtime,
            from_daemon,
            mut applied_config_mtime_ms,
            mut applied_at_ms,
            mut apply_status,
            mut apply_errors,
            mut config_parse_error,
            mut last_driver_loaded,
            mut retry_count,
            mut next_retry_at_ms,
            mut empty_file_since_ms,
            mut last_drift_check_ms,
            mut limit_baseline,
            mut boot_baseline,
            mut boot_baseline_checked,
            mut last_applied_config,
        ) = {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.smu.clone(),
                st.config_path.clone(),
                st.config.clone(),
                st.saved_config.clone(),
                st.last_disk_mtime,
                st.from_daemon,
                st.applied_config_mtime_ms,
                st.applied_at_ms,
                st.apply_status.clone(),
                st.apply_errors.clone(),
                st.config_parse_error,
                st.last_driver_loaded,
                st.retry_count,
                st.next_retry_at_ms,
                st.empty_file_since_ms,
                st.last_drift_check_ms,
                st.limit_baseline.clone(),
                st.boot_baseline.clone(),
                st.boot_baseline_checked,
                st.last_applied_config.clone(),
            )
        };

        let mut did_mutate_apply_state = false;
        let mut did_apply_this_tick = false;

        // 1. Check config_path metadata and load/apply unlocked
        match std::fs::symlink_metadata(&config_path) {
            Ok(meta) if !meta.file_type().is_file() => {
                // Symlink, FIFO, socket, or directory at config_path (#57)
                let err_msg = format!(
                    "Refusing to read config {}: not a regular file",
                    config_path.display()
                );
                if !config_parse_error || apply_errors.first() != Some(&err_msg) {
                    eprintln!("[cpu-adjust] {}", err_msg);
                }
                last_disk_mtime = None;
                empty_file_since_ms = None;
                config_parse_error = true;
                retry_count = 0;
                next_retry_at_ms = 0;
                apply_status = "error".to_string();
                apply_errors = vec![err_msg];
                if from_daemon {
                    applied_at_ms = now_ms();
                }
                did_mutate_apply_state = true;
            }
            Ok(meta) => {
                let current_mtime = meta.modified().ok();
                if current_mtime != last_disk_mtime || empty_file_since_ms.is_some() {
                    match CpuAdjustConfig::load_from_path_for_daemon(&config_path) {
                        Ok((disk_cfg, warnings, fd_mtime)) => {
                            for w in &warnings {
                                eprintln!("Config warning ({}): {}", config_path.display(), w);
                            }
                            empty_file_since_ms = None;
                            let current_cpu = smu.cpu_model_name();
                            let cpu_mismatch_notice = if from_daemon {
                                disk_cfg
                                    .cpu_model
                                    .as_ref()
                                    .filter(|saved| *saved != &current_cpu)
                                    .map(|saved| {
                                        format!(
                                            "New CPU detected (config was for '{}', loaded CPU is '{}'); reset {} to BIOS defaults",
                                            saved,
                                            current_cpu,
                                            config_path.display()
                                        )
                                    })
                            } else {
                                None
                            };

                            if let Some(notice) = cpu_mismatch_notice {
                                let reset_cfg = CpuAdjustConfig::default_for_cpu(&current_cpu);
                                if let Err(e) =
                                    CpuAdjustConfig::overwrite_file_forced(&config_path, |c| {
                                        *c = reset_cfg.clone();
                                        Ok(())
                                    })
                                {
                                    eprintln!(
                                        "[cpu-adjust] Warning: failed to reset {} after CPU change: {}",
                                        config_path.display(),
                                        e
                                    );
                                }
                                eprintln!("[cpu-adjust] {}", notice);
                                let effective_mtime =
                                    file_mtime(&config_path).or(fd_mtime).or(current_mtime);
                                last_disk_mtime = effective_mtime;
                                let mtime_ms = mtime_to_ms(effective_mtime);
                                saved_config = reset_cfg.clone();
                                config = reset_cfg;
                                config_parse_error = false;
                                ensure_boot_baseline(
                                    &smu,
                                    from_daemon,
                                    &mut boot_baseline,
                                    &mut boot_baseline_checked,
                                );
                                let (res, next_applied) = apply_config_with_baseline(
                                    &smu,
                                    &config,
                                    last_applied_config.as_ref(),
                                    boot_baseline.as_ref(),
                                );
                                last_applied_config = next_applied;
                                if let Some(ref applied_cfg) = last_applied_config {
                                    BootBaseline::save_last_applied(&smu, applied_cfg);
                                }
                                applied_config_mtime_ms = mtime_ms;
                                applied_at_ms = now_ms();
                                last_driver_loaded = smu.is_driver_loaded();
                                did_apply_this_tick = true;
                                did_mutate_apply_state = true;
                                if res.is_ok() {
                                    limit_baseline =
                                        AppliedLimitBaseline::capture_from_smu(&smu, &config);
                                    apply_status = "ok".to_string();
                                    let mut reset_warnings = vec![notice];
                                    reset_warnings.extend(limit_baseline.clamp_warnings.clone());
                                    reset_warnings.extend(res.warnings);
                                    apply_errors = reset_warnings;
                                    retry_count = 0;
                                    next_retry_at_ms = 0;
                                } else {
                                    apply_status = "error".to_string();
                                    let mut errs = vec![notice];
                                    errs.extend(res.errors);
                                    apply_errors = errs;
                                    retry_count = 1;
                                    next_retry_at_ms = now_ms() + 30_000;
                                }
                            } else {
                                let effective_mtime = fd_mtime.or(current_mtime);
                                last_disk_mtime = effective_mtime;
                                let mtime_ms = mtime_to_ms(effective_mtime);

                                if let Err(topo_err) =
                                    validate_config_topology(&disk_cfg, &smu.cpu_dir)
                                {
                                    eprintln!(
                                        "[cpu-adjust] Topology validation error in {}: {}",
                                        config_path.display(),
                                        topo_err
                                    );
                                    config_parse_error = true;
                                    retry_count = 0;
                                    next_retry_at_ms = 0;
                                    apply_status = "error".to_string();
                                    apply_errors = vec![topo_err];
                                    if from_daemon {
                                        applied_config_mtime_ms = mtime_ms;
                                        applied_at_ms = now_ms();
                                    }
                                    did_mutate_apply_state = true;
                                } else {
                                    saved_config = disk_cfg.clone();
                                    config = disk_cfg;
                                    config_parse_error = false;
                                    if from_daemon {
                                        ensure_boot_baseline(
                                            &smu,
                                            from_daemon,
                                            &mut boot_baseline,
                                            &mut boot_baseline_checked,
                                        );
                                        let (res, next_applied) = apply_config_with_baseline(
                                            &smu,
                                            &config,
                                            last_applied_config.as_ref(),
                                            boot_baseline.as_ref(),
                                        );
                                        last_applied_config = next_applied;
                                        if let Some(ref applied_cfg) = last_applied_config {
                                            BootBaseline::save_last_applied(&smu, applied_cfg);
                                        }
                                        applied_config_mtime_ms = mtime_ms;
                                        applied_at_ms = now_ms();
                                        last_driver_loaded = smu.is_driver_loaded();
                                        did_apply_this_tick = true;
                                        if res.is_ok() {
                                            limit_baseline = AppliedLimitBaseline::capture_from_smu(
                                                &smu, &config,
                                            );
                                            apply_status = "ok".to_string();
                                            let mut warnings =
                                                limit_baseline.clamp_warnings.clone();
                                            warnings.extend(res.warnings);
                                            apply_errors = warnings;
                                            retry_count = 0;
                                            next_retry_at_ms = 0;
                                        } else {
                                            apply_status = "error".to_string();
                                            apply_errors = res.errors;
                                            retry_count = 1;
                                            next_retry_at_ms = now_ms() + 30_000;
                                        }
                                    } else {
                                        // Offline fallback mode (#35): clear stale parse errors once valid
                                        apply_status = "offline".to_string();
                                        apply_errors.clear();
                                    }
                                    did_mutate_apply_state = true;
                                }
                            }
                        }
                        Err(ConfigLoadError::Transient(msg)) => {
                            // Never consume last_disk_mtime and never set config_parse_error on transient read/empty errors (#1, #16, #22)
                            let now = now_ms();
                            if msg.contains("empty") {
                                let since = *empty_file_since_ms.get_or_insert(now);
                                if now.saturating_sub(since) >= 5_000 {
                                    apply_status = "error".to_string();
                                    apply_errors = vec![msg];
                                }
                            } else {
                                apply_status = "error".to_string();
                                apply_errors = vec![msg];
                                retry_count = 1;
                                next_retry_at_ms = now + 1_000;
                            }
                            did_mutate_apply_state = true;
                        }
                        Err(
                            ConfigLoadError::InvalidFile(err)
                            | ConfigLoadError::ParseOrValidate(err),
                        ) => {
                            empty_file_since_ms = None;
                            last_disk_mtime = current_mtime;
                            config_parse_error = true;
                            retry_count = 0;
                            next_retry_at_ms = 0;
                            let mtime_ms = mtime_to_ms(current_mtime);
                            eprintln!(
                                "[cpu-adjust] Invalid configuration in {}: {}",
                                config_path.display(),
                                err
                            );
                            apply_status = "error".to_string();
                            apply_errors = vec![err];
                            if from_daemon {
                                applied_config_mtime_ms = mtime_ms;
                                applied_at_ms = now_ms();
                            }
                            did_mutate_apply_state = true;
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if last_disk_mtime.is_some() {
                    let err_msg =
                        format!("Configuration file {} was removed", config_path.display());
                    last_disk_mtime = None;
                    empty_file_since_ms = None;
                    config_parse_error = true;
                    retry_count = 0;
                    next_retry_at_ms = 0;
                    if from_daemon {
                        applied_at_ms = now_ms();
                        apply_status = "error".to_string();
                        apply_errors = vec![err_msg];
                    }
                    did_mutate_apply_state = true;
                }
            }
            Err(e) => {
                // Transient filesystem metadata error: do not consume mtime or set config_parse_error
                let err_msg = format!(
                    "Transient error inspecting config {}: {}",
                    config_path.display(),
                    e.kind()
                );
                apply_status = "error".to_string();
                apply_errors = vec![err_msg];
                did_mutate_apply_state = true;
            }
        }

        // 2. If the previous apply failed due to a transient hardware/driver error (not a config parse error),
        //    retry immediately when `ryzen_smu` appears or when the 30–60s backoff timer expires.
        if !did_apply_this_tick && from_daemon && apply_status == "error" && !config_parse_error {
            let drv_now = smu.is_driver_loaded();
            let driver_appeared = drv_now && !last_driver_loaded;
            let now = now_ms();
            let backoff_due = next_retry_at_ms > 0 && now >= next_retry_at_ms;
            last_driver_loaded = drv_now;
            if driver_appeared || backoff_due {
                ensure_boot_baseline(
                    &smu,
                    from_daemon,
                    &mut boot_baseline,
                    &mut boot_baseline_checked,
                );
                let (res, next_applied) = apply_config_with_baseline(
                    &smu,
                    &config,
                    last_applied_config.as_ref(),
                    boot_baseline.as_ref(),
                );
                last_applied_config = next_applied;
                if let Some(ref applied_cfg) = last_applied_config {
                    BootBaseline::save_last_applied(&smu, applied_cfg);
                }
                applied_config_mtime_ms = mtime_to_ms(last_disk_mtime);
                applied_at_ms = now;
                did_apply_this_tick = true;
                did_mutate_apply_state = true;
                if res.is_ok() {
                    limit_baseline = AppliedLimitBaseline::capture_from_smu(&smu, &config);
                    apply_status = "ok".to_string();
                    let mut warnings = limit_baseline.clamp_warnings.clone();
                    warnings.extend(res.warnings);
                    apply_errors = warnings;
                    retry_count = 0;
                    next_retry_at_ms = 0;
                } else {
                    apply_status = "error".to_string();
                    apply_errors = res.errors;
                    retry_count = retry_count.saturating_add(1);
                    let delay_ms = if retry_count <= 1 { 30_000 } else { 60_000 };
                    next_retry_at_ms = now + delay_ms;
                }
            }
        } else if !did_apply_this_tick {
            last_driver_loaded = smu.is_driver_loaded();
        }

        // 3. Collect SMU and sysfs telemetry unlocked
        let drv_loaded = smu.is_driver_loaded();
        let verified_res = if drv_loaded { Some(smu.verify()) } else { None };
        let verified_opt = verified_res.as_ref().and_then(|r| r.as_ref().ok());
        let smu_verify_err = verified_res
            .as_ref()
            .and_then(|r| r.as_ref().err())
            .map(|e| format!("SMU not verified: {}", e));

        let smu_info = if drv_loaded {
            smu.read_info().ok()
        } else {
            None
        };
        let mut pm_table = verified_opt.and_then(|v| v.read_pm_table().ok());
        let mut live_margins_opt: Option<Vec<i16>> = if drv_loaded && smu.has_smu_privilege() {
            verified_opt.and_then(|v| {
                v.get_all_core_co_margins()
                    .or_else(|_| v.get_all_core_co_margins())
                    .ok()
            })
        } else {
            None
        };

        // 4. Periodic drift correction owned by this single worker (Design Decision 2; Round 4 fixes #2, #3, #4, #5, #13, #14)
        let now_for_drift = now_ms();
        let poll_interval_ms = config
            .poll_interval_secs
            .clamp(5, 86_400)
            .saturating_mul(1000);
        if from_daemon
            && !did_apply_this_tick
            && !config_parse_error
            && apply_status == "ok"
            && drv_loaded
            && verified_opt.is_some()
            && now_for_drift.saturating_sub(last_drift_check_ms) >= poll_interval_ms
        {
            last_drift_check_ms = now_for_drift;
            let mut drifted = false;

            match validate_per_core_co_topology_from(&smu.cpu_dir) {
                Ok(_) => {
                    // Per-core-capable CPU (1x8 / 2x8):
                    // Only check CO drift when readback succeeded. If a 0xD5 readback failed (`None`),
                    // treat CO as "unknown" and skip CO drift for this tick — NEVER blind-write
                    // SetAllDldoPsmMargin on a per-core-capable part (#2, #13).
                    if let Some(ref live) = live_margins_opt {
                        for (core_id, &live_val) in live.iter().enumerate() {
                            if let Some(expected) = config.effective_core_offset(core_id) {
                                if live_val != expected {
                                    drifted = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    // Partially fused 6-core-per-CCD SKU:
                    // Re-assert uniform CO only if every core's effective value equals the same uniform value (#2, #3, #5, #13).
                    if smu.has_smu_privilege() {
                        let num_cores = smu.num_cores();
                        if let Ok(Some(margin)) = config.uniform_effective_core_offset(num_cores) {
                            if let Some(verified) = verified_opt {
                                if let Err(e) = verified.set_all_core_co_margin(margin) {
                                    applied_at_ms = now_for_drift;
                                    apply_status = "error".to_string();
                                    apply_errors = vec![format!(
                                        "Failed to re-assert uniform Curve Optimizer offset ({}): {}",
                                        margin, e
                                    )];
                                    retry_count = 1;
                                    next_retry_at_ms = now_for_drift + 30_000;
                                    did_mutate_apply_state = true;
                                }
                            }
                        }
                    }
                }
            }

            if !drifted {
                if let Some(ref pm) = pm_table {
                    if limit_baseline.has_drifted(&config, pm) {
                        drifted = true;
                    }
                }
            }

            if drifted {
                let res = apply_config(&smu, &config);
                applied_config_mtime_ms = mtime_to_ms(last_disk_mtime);
                applied_at_ms = now_for_drift;
                last_driver_loaded = smu.is_driver_loaded();
                did_mutate_apply_state = true;
                if res.is_ok() {
                    pm_table = verified_opt.and_then(|v| v.read_pm_table().ok());
                    limit_baseline =
                        AppliedLimitBaseline::from_pm_table(&config, pm_table.as_ref());
                    apply_status = "ok".to_string();
                    apply_errors = limit_baseline.clamp_warnings.clone();
                    retry_count = 0;
                    next_retry_at_ms = 0;
                    live_margins_opt = verified_opt.and_then(|v| v.get_all_core_co_margins().ok());
                } else {
                    apply_status = "error".to_string();
                    apply_errors = res.errors;
                    retry_count = 1;
                    next_retry_at_ms = now_for_drift + 30_000;
                }
            }
        }

        let board = read_board_telemetry_from(&smu.hwmon_dir);
        let smu_adv = smu.read_smu_advanced_telemetry(
            verified_opt,
            config.tdc_soc_limit_a,
            config.edc_soc_limit_a,
            config.prochot_ramp_ms,
        );
        let pstate = read_amd_pstate_telemetry_from(&smu.cpu_dir);
        let igpu = read_igpu_telemetry_from(&smu.drm_dir, &board);
        let topologies = read_core_topologies_from(&smu.cpu_dir);
        let num_cores = topologies.len().max(1);

        let mut cores = Vec::with_capacity(num_cores);
        let mut max_freq_mhz = 0u32;
        let mut sum_freq_mhz = 0u32;

        for (seq_idx, topo) in topologies.into_iter().enumerate() {
            let (tier, recommended_co) = cppc_tier_info(topo.cppc_ranking);

            let pm_clk_mhz = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| (pm.core_clk_ghz[seq_idx] * 1000.0).round() as u32)
                .unwrap_or(0);
            let cur_freq_mhz = if pm_clk_mhz > 0 {
                pm_clk_mhz
            } else {
                topo.cur_freq_mhz.unwrap_or(0)
            };
            let eff_freq_mhz = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| (pm.core_eff_clk_ghz[seq_idx] * 1000.0).round() as u32)
                .unwrap_or(cur_freq_mhz);
            let temp_c = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| pm.core_temp_c[seq_idx])
                .unwrap_or_else(|| board.tccd1_c.or(board.tctl_c).unwrap_or(0.0));
            let voltage_v = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| pm.core_voltage_v[seq_idx])
                .unwrap_or_else(|| board.vcore_mv.map(|mv| mv as f32 / 1000.0).unwrap_or(0.0));
            let power_w = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| pm.core_power_w[seq_idx])
                .unwrap_or(0.0);
            let c0_pct = pm_table
                .as_ref()
                .filter(|_| seq_idx < MAX_RYZEN_CORES)
                .map(|pm| pm.core_c0_pct[seq_idx])
                .unwrap_or(0.0);

            if cur_freq_mhz > max_freq_mhz {
                max_freq_mhz = cur_freq_mhz;
            }
            sum_freq_mhz += cur_freq_mhz;

            let live_co_opt = live_margins_opt
                .as_ref()
                .and_then(|m| m.get(seq_idx).copied());
            let saved_co_opt = saved_config.effective_core_offset(seq_idx);

            cores.push(CoreStatusSnapshot {
                core_id: seq_idx,
                threads: topo.threads,
                cppc_ranking: topo.cppc_ranking,
                tier,
                recommended_co,
                cur_freq_mhz,
                eff_freq_mhz,
                temp_c,
                voltage_v,
                power_w,
                c0_pct,
                live_co_opt,
                saved_co_opt,
            });
        }

        let avg_freq_mhz = sum_freq_mhz / (num_cores as u32);
        let tctl_c = board
            .tctl_c
            .or_else(|| pm_table.as_ref().map(|p| p.tctl_value_c))
            .unwrap_or(0.0);
        let tccd1_c = board.tccd1_c.unwrap_or(tctl_c);
        let tctl_limit_c = pm_table
            .as_ref()
            .map(|p| p.tctl_limit_c)
            .filter(|&v| v > 0.0)
            .or_else(|| config.tctl_max_c.map(|v| v as f32))
            .unwrap_or(DEFAULT_TCTL_MAX_C as f32);
        let ppt_w = pm_table
            .as_ref()
            .map(|p| p.ppt_value_w)
            .or(board.igpu_power_w)
            .unwrap_or(0.0);
        let vcore_v = pm_table
            .as_ref()
            .map(|p| p.vddcr_cpu_v)
            .filter(|&v| v > 0.1)
            .or_else(|| board.vcore_mv.map(|mv| mv as f32 / 1000.0))
            .unwrap_or(0.0);
        let primary_fan_rpm = board.fans_rpm.first().map(|(_, rpm)| *rpm).unwrap_or(0);
        let cpu_name = smu.cpu_model_name();
        let board_name = smu.board_name();

        let mut snap_apply_errors = apply_errors.clone();
        if let Some(verr) = smu_verify_err {
            if !snap_apply_errors.iter().any(|e| {
                e.contains("SMU not verified") || e.contains("Unsafe to send SMU commands")
            }) {
                snap_apply_errors.push(verr);
            }
        }

        // 5. Re-acquire lock briefly to commit changed fields and cached snapshot (Design Decision 2)
        ensure_boot_baseline(
            &smu,
            from_daemon,
            &mut boot_baseline,
            &mut boot_baseline_checked,
        );
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        if did_mutate_apply_state {
            st.config = config.clone();
            st.saved_config = saved_config;
            st.last_disk_mtime = last_disk_mtime;
            st.applied_config_mtime_ms = applied_config_mtime_ms;
            st.applied_at_ms = applied_at_ms;
            st.apply_status = apply_status.clone();
            st.apply_errors = apply_errors;
            st.config_parse_error = config_parse_error;
            st.retry_count = retry_count;
            st.next_retry_at_ms = next_retry_at_ms;
            st.empty_file_since_ms = empty_file_since_ms;
            st.limit_baseline = limit_baseline;
            st.boot_baseline = boot_baseline.clone();
            st.boot_baseline_checked = boot_baseline_checked;
            st.last_applied_config = last_applied_config;
        } else {
            st.boot_baseline = boot_baseline.clone();
            st.boot_baseline_checked = boot_baseline_checked;
        }
        st.last_driver_loaded = last_driver_loaded;
        st.last_drift_check_ms = last_drift_check_ms;

        if record_history {
            let ts_ms = now_ms();
            if st.history.len() >= MAX_HISTORY_POINTS {
                st.history.pop_front();
            }
            st.history.push_back(HistoryPoint {
                ts_ms,
                tctl_c,
                tccd1_c,
                tctl_limit_c,
                ppt_w,
                max_freq_mhz,
                avg_freq_mhz,
                vcore_v,
                fan_rpm: primary_fan_rpm,
            });
        }

        let boot_baseline_co_available = boot_baseline
            .as_ref()
            .and_then(|b| b.core_margins.as_ref())
            .is_some();
        let boot_baseline_limits_available = boot_baseline
            .as_ref()
            .map(|b| {
                b.tctl_limit_c.is_some()
                    || b.ppt_limit_w.is_some()
                    || b.tdc_limit_a.is_some()
                    || b.edc_limit_a.is_some()
            })
            .unwrap_or(false);

        let snap = SystemSnapshot {
            drv_loaded,
            cpu_name,
            board_name,
            from_daemon,
            boot_baseline_co_available,
            boot_baseline_limits_available,
            config_mtime_ms: mtime_to_ms(last_disk_mtime),
            applied_config_mtime_ms,
            applied_at_ms,
            apply_status,
            apply_errors: snap_apply_errors,
            smu_info,
            pm_table,
            board,
            smu_adv,
            pstate,
            igpu,
            config_path,
            config,
            cores,
            history: st.history.iter().cloned().collect(),
        };
        st.cached_snapshot = Some(snap.clone());
        snap
    }

    /// Returns the background sampler's cached snapshot (populating it once if empty).
    #[cfg(test)]
    pub fn get_cached_snapshot(&mut self) -> SystemSnapshot {
        if let Some(ref snap) = self.cached_snapshot {
            return snap.clone();
        }
        self.collect_snapshot(true)
    }
}

fn send_http_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        content_type,
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn send_json_error(stream: &mut TcpStream, code: &str, msg: &str) {
    let payload = format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(msg));
    send_http_response(
        stream,
        code,
        "application/json; charset=utf-8",
        payload.as_bytes(),
    );
}

/// Handles a read-only HTTP request against `DaemonSharedState`'s cached snapshot.
/// Any non-GET method returns `405 Method Not Allowed`.
pub fn handle_api_request(
    method: &str,
    path: &str,
    state: &Arc<Mutex<DaemonSharedState>>,
) -> (String, &'static str, Vec<u8>) {
    if method != "GET" {
        let msg = format!(
            "{{\"ok\":false,\"error\":\"Method {} not allowed: daemon HTTP API is read-only\"}}",
            json_escape(method)
        );
        return (
            "405 Method Not Allowed".to_string(),
            "application/json; charset=utf-8",
            msg.into_bytes(),
        );
    }

    let get_snap = || {
        let cached = {
            let st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.cached_snapshot.clone()
        };
        cached.unwrap_or_else(|| {
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.collect_snapshot(false)
        })
    };

    match path {
        "/api/status" => {
            let snap = get_snap();
            (
                "200 OK".to_string(),
                "application/json; charset=utf-8",
                snapshot_to_json(&snap).into_bytes(),
            )
        }
        "/api/status.kv" => {
            let snap = get_snap();
            (
                "200 OK".to_string(),
                "text/plain; charset=utf-8",
                snapshot_to_kv(&snap).into_bytes(),
            )
        }
        _ => {
            let msg = format!(
                "{{\"ok\":false,\"error\":\"Route not found: {} {}\"}}",
                json_escape(method),
                json_escape(path)
            );
            (
                "404 Not Found".to_string(),
                "application/json; charset=utf-8",
                msg.into_bytes(),
            )
        }
    }
}

/// Read-only HTTP client used by the Native Rust X11 GUI (`src/gui/`), TUI (`src/tui.rs`), and CLI (`src/main.rs`)
/// to poll telemetry and apply status from `cpu-adjust.service` over `127.0.0.1:11988` (with local read-only fallback).
pub struct BackendClient {
    pub addr: String,
    pub proc_dir: PathBuf,
    pub fallback_state: Arc<Mutex<DaemonSharedState>>,
    pub last_untrusted_listener_error: Mutex<Option<String>>,
}

impl BackendClient {
    pub fn new(addr: &str, smu: RyzenSmu, config_path: &Path) -> Self {
        let proc_dir = smu.proc_dir.clone();
        let (cfg, init_err) = if config_path.exists() {
            match CpuAdjustConfig::load_from_path(config_path) {
                Ok(c) => (c, None),
                Err(e) => (CpuAdjustConfig::default(), Some(e)),
            }
        } else {
            (CpuAdjustConfig::default(), None)
        };
        Self {
            addr: addr.to_string(),
            proc_dir,
            fallback_state: Arc::new(Mutex::new(DaemonSharedState::new_with_mode(
                smu,
                config_path.to_path_buf(),
                cfg,
                false,
                init_err,
            ))),
            last_untrusted_listener_error: Mutex::new(None),
        }
    }

    pub fn untrusted_listener_error(&self) -> Option<String> {
        self.last_untrusted_listener_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Updates the local fallback state after a root direct-apply (`apply_config`) when no daemon
    /// is running, so subsequent `fetch_snapshot()` calls reflect the direct-apply status,
    /// warnings (e.g. `"stops managing; current value stays active until reboot"`), and boot baseline.
    pub fn record_direct_apply(&self, res: &crate::smu::ApplyResult) {
        let mut st = self
            .fallback_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.applied_config_mtime_ms = mtime_to_ms(st.last_disk_mtime);
        st.applied_at_ms = now_ms();
        st.boot_baseline_checked = false;
        let smu_clone = st.smu.clone();
        let st_ref: &mut DaemonSharedState = &mut *st;
        ensure_boot_baseline(
            &smu_clone,
            false,
            &mut st_ref.boot_baseline,
            &mut st_ref.boot_baseline_checked,
        );
        if res.is_ok() {
            st.apply_status = "ok".to_string();
            st.apply_errors = res.warnings.clone();
        } else {
            st.apply_status = "error".to_string();
            st.apply_errors = res.errors.clone();
        }
        st.cached_snapshot = None;
    }

    fn raw_get_request(&self, path: &str) -> Result<(u16, String), String> {
        // Design Decision 5 (#4): strictly validate client target address (127.0.0.1 or ::1 only).
        let sock_addr = match validate_loopback_bind_addr(&self.addr) {
            Ok(sa) => sa,
            Err(e) => {
                *self
                    .last_untrusted_listener_error
                    .lock()
                    .unwrap_or_else(|err| err.into_inner()) = Some(e.clone());
                return Err(e);
            }
        };

        let timeout = Duration::from_millis(450);
        let mut stream = TcpStream::connect_timeout(&sock_addr, timeout)
            .map_err(|e| format!("Connect {} failed: {}", self.addr, e))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        // Design Decision 5 (#3): verify the connected peer's server-side ESTABLISHED socket UID in /proc/net/tcp(6)
        // after connect_timeout succeeds, before sending or trusting any HTTP data.
        let should_check_proc = self.proc_dir == Path::new("/proc")
            || self.proc_dir.join("net/tcp").exists()
            || self.proc_dir.join("net/tcp6").exists();
        if should_check_proc {
            let local_addr = stream
                .local_addr()
                .map_err(|e| format!("getsockname failed: {}", e))?;
            let peer_addr = stream.peer_addr().unwrap_or(sock_addr);
            match verify_connected_peer_uid_from_proc(&self.proc_dir, local_addr, peer_addr) {
                ListenerUidCheck::RootOwned => {
                    *self
                        .last_untrusted_listener_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                }
                ListenerUidCheck::NonRootOwned { port, uid } => {
                    let msg = format!("port {} is held by a non-root process (uid {})", port, uid);
                    *self
                        .last_untrusted_listener_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
                    return Err(msg);
                }
                ListenerUidCheck::NotFound => {
                    *self
                        .last_untrusted_listener_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                    return Err("Connected socket not found in /proc/net/tcp".to_string());
                }
            }
        } else {
            *self
                .last_untrusted_listener_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }

        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            path, self.addr
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("Write failed: {}", e))?;
        let mut resp = String::new();
        (&mut stream)
            .take(MAX_HTTP_RESPONSE_BYTES + 1)
            .read_to_string(&mut resp)
            .map_err(|e| format!("Read failed: {}", e))?;
        if resp.len() as u64 > MAX_HTTP_RESPONSE_BYTES {
            return Err("HTTP response exceeds maximum allowed size".to_string());
        }

        let (hdr, resp_body) = resp
            .split_once("\r\n\r\n")
            .ok_or_else(|| "Invalid HTTP response".to_string())?;
        let status_code = hdr
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(500);
        Ok((status_code, resp_body.to_string()))
    }

    /// Attempts to fetch a snapshot from the running daemon; returns `None` if the daemon is unreachable,
    /// if `self.addr` is not strict localhost (`127.0.0.1` or `::1`), or if the connected peer is not owned by uid 0.
    pub fn fetch_daemon_snapshot(&self) -> Option<SystemSnapshot> {
        if let Err(e) = validate_loopback_bind_addr(&self.addr) {
            *self
                .last_untrusted_listener_error
                .lock()
                .unwrap_or_else(|err| err.into_inner()) = Some(e);
            return None;
        }

        // Clear any stale untrusted-listener error before attempting a fresh connection;
        // `raw_get_request` populates it if a non-root process accepts the connection.
        *self
            .last_untrusted_listener_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;

        if let Ok((200, kv_body)) = self.raw_get_request("/api/status.kv") {
            if let Ok(snap) = parse_kv_to_snapshot(&kv_body) {
                return Some(snap);
            }
        }
        None
    }

    /// Fetches the current snapshot from the daemon, or falls back to local sysfs telemetry if the daemon is offline
    /// or untrusted.
    pub fn fetch_snapshot(&self) -> SystemSnapshot {
        if let Some(snap) = self.fetch_daemon_snapshot() {
            return snap;
        }
        let mut snap = DaemonSharedState::step_unlocked(&self.fallback_state, true);
        if let Some(err) = self.untrusted_listener_error() {
            snap.apply_status = "error".to_string();
            if !snap.apply_errors.contains(&err) {
                snap.apply_errors.insert(0, err);
            }
        }
        snap
    }
}

struct ActiveClientGuard(Arc<AtomicUsize>);

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn handle_client(mut stream: TcpStream, server_port: u16, state: Arc<Mutex<DaemonSharedState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let deadline = Instant::now() + Duration::from_secs(2);

    let peer_ip = match stream.peer_addr() {
        Ok(addr) => addr.ip(),
        Err(_) => {
            send_json_error(
                &mut stream,
                "403 Forbidden",
                "Forbidden: unknown peer address",
            );
            return;
        }
    };
    if !peer_ip.is_loopback() {
        send_json_error(
            &mut stream,
            "403 Forbidden",
            "Forbidden: peer address is not loopback",
        );
        return;
    }

    let mut buf = [0u8; MAX_HTTP_REQUEST_BYTES];
    let mut total_read = 0usize;
    let mut header_end = None;

    loop {
        if Instant::now() >= deadline {
            break;
        }
        match stream.read(&mut buf[total_read..]) {
            Ok(0) => break,
            Ok(n) => {
                total_read += n;
                if let Some(pos) = buf[..total_read].windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    break;
                }
                if total_read == buf.len() {
                    send_json_error(
                        &mut stream,
                        "413 Payload Too Large",
                        "Request headers exceed maximum allowed size",
                    );
                    return;
                }
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if Instant::now() >= deadline {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    if total_read == 0 {
        return;
    }

    let Some(hdr_end) = header_end else {
        send_json_error(
            &mut stream,
            "400 Bad Request",
            "Malformed or incomplete HTTP request headers",
        );
        return;
    };

    let headers_part = String::from_utf8_lossy(&buf[..hdr_end]);
    let mut lines = headers_part.lines();
    let Some(first_line) = lines.next() else {
        send_json_error(&mut stream, "400 Bad Request", "Empty HTTP request line");
        return;
    };
    let mut parts = first_line.split_whitespace();
    let Some(method) = parts.next() else {
        send_json_error(&mut stream, "400 Bad Request", "Missing HTTP method");
        return;
    };
    let Some(raw_path) = parts.next() else {
        send_json_error(&mut stream, "400 Bad Request", "Missing HTTP request path");
        return;
    };
    let path = raw_path.split('?').next().unwrap_or("/");

    let mut host_hdr: Option<String> = None;
    let mut origin_hdr: Option<String> = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("host") {
                host_hdr = Some(v.trim().to_string());
            } else if key.eq_ignore_ascii_case("origin") {
                origin_hdr = Some(v.trim().to_string());
            }
        }
    }

    if let Err(trust_err) = is_trusted_request(
        peer_ip,
        server_port,
        host_hdr.as_deref(),
        origin_hdr.as_deref(),
    ) {
        send_json_error(&mut stream, "403 Forbidden", &trust_err);
        return;
    }

    let (status, ctype, payload) = handle_api_request(method, path, &state);
    send_http_response(&mut stream, &status, ctype, &payload);
}

fn spawn_supervised_sampler(
    sampler_state: Arc<Mutex<DaemonSharedState>>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    thread::Builder::new()
        .name("cpu-adjust-sampler".to_string())
        .spawn(move || loop {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            let state_for_tick = Arc::clone(&sampler_state);
            let shutdown_for_tick = Arc::clone(&shutdown);
            let tick_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                for _ in 0..10 {
                    if shutdown_for_tick.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                let _ = DaemonSharedState::step_unlocked(&state_for_tick, true);
            }));
            if tick_res.is_err() {
                eprintln!("[cpu-adjust] Background sampler caught panic; restarting loop after 1s");
                thread::sleep(Duration::from_millis(1000));
            }
        })
        .map(|_| ())
        .map_err(|e| format!("Failed to spawn background sampler thread: {}", e))
}

fn run_listener_accept_loop(
    listener: TcpListener,
    local_port: u16,
    server_state: Arc<Mutex<DaemonSharedState>>,
    shutdown: Arc<AtomicBool>,
) {
    let active_clients = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(stream) = incoming {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            let prev = active_clients.fetch_add(1, Ordering::SeqCst);
            if prev >= MAX_CONCURRENT_HTTP_CLIENTS {
                active_clients.fetch_sub(1, Ordering::SeqCst);
                drop(stream);
                continue;
            }
            let guard = ActiveClientGuard(Arc::clone(&active_clients));
            let st = Arc::clone(&server_state);
            if let Err(e) = thread::Builder::new()
                .name("cpu-adjust-http-client".to_string())
                .spawn(move || {
                    let _guard = guard;
                    handle_client(stream, local_port, st);
                })
            {
                eprintln!("[cpu-adjust] Failed to spawn HTTP client thread: {}", e);
            }
        }
    }
}

/// Handle returned by [`start_daemon_background_services`] that owns the shared state,
/// exposes the bound HTTP port (including after bind-retry or ephemeral `:0` binding),
/// and signals clean shutdown of the background threads on `Drop`.
pub struct DaemonServiceHandle {
    pub state: Arc<Mutex<DaemonSharedState>>,
    pub bind_ip: IpAddr,
    pub bound_port: Arc<AtomicU16>,
    pub shutdown: Arc<AtomicBool>,
}

impl DaemonServiceHandle {
    /// Waits briefly (up to `timeout`) for the listener thread to bind and returns the bound port,
    /// or `0` if the port is still contested.
    #[cfg(test)]
    pub fn wait_for_bound_port(&self, timeout: Duration) -> u16 {
        let start = Instant::now();
        loop {
            let p = self.bound_port.load(Ordering::SeqCst);
            if p != 0 {
                return p;
            }
            if start.elapsed() >= timeout {
                return 0;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl std::ops::Deref for DaemonServiceHandle {
    type Target = Arc<Mutex<DaemonSharedState>>;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl Drop for DaemonServiceHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let port = self.bound_port.load(Ordering::SeqCst);
        if port != 0 {
            let _ = TcpStream::connect_timeout(
                &SocketAddr::new(self.bind_ip, port),
                Duration::from_millis(50),
            );
        }
    }
}

const BIND_RETRY_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_secs(5)
};

/// Starts the single daemon background apply/telemetry worker and spawns the HTTP listener thread.
/// If binding `bind_addr` fails (e.g. port 11988 is temporarily held by another process), the daemon
/// does NOT exit: it applies and watches the config and retries binding periodically.
pub fn start_daemon_background_services(
    bind_addr: &str,
    smu: RyzenSmu,
    config_path: &Path,
    initial_cfg: CpuAdjustConfig,
    initial_mtime: Option<SystemTime>,
    initial_config_error: Option<String>,
) -> Result<DaemonServiceHandle, String> {
    let sock_addr = validate_loopback_bind_addr(bind_addr)?;

    let state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
        smu,
        config_path.to_path_buf(),
        initial_cfg,
        initial_mtime,
        true,
        initial_config_error.clone(),
    )));

    {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        if initial_config_error.is_none() {
            st.apply_current_config();
        }
        let _ = st.collect_snapshot(true);
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    let bound_port = Arc::new(AtomicU16::new(0));

    if let Err(e) = spawn_supervised_sampler(Arc::clone(&state), Arc::clone(&shutdown)) {
        eprintln!("[cpu-adjust] Error: {}", e);
        return Err(e);
    }

    let server_state = Arc::clone(&state);
    let listener_shutdown = Arc::clone(&shutdown);
    let listener_port = Arc::clone(&bound_port);
    if let Err(e) = thread::Builder::new()
        .name("cpu-adjust-http-listener".to_string())
        .spawn(move || {
            let listener = loop {
                if listener_shutdown.load(Ordering::SeqCst) {
                    return;
                }
                match TcpListener::bind(sock_addr) {
                    Ok(l) => break l,
                    Err(e) => {
                        eprintln!(
                            "[cpu-adjust] Warning: Failed to bind HTTP server on {}: {} (continuing config watch; retrying bind)",
                            sock_addr, e
                        );
                        let sleep_step = Duration::from_millis(50);
                        let mut slept = Duration::ZERO;
                        while slept < BIND_RETRY_INTERVAL {
                            if listener_shutdown.load(Ordering::SeqCst) {
                                return;
                            }
                            thread::sleep(sleep_step);
                            slept += sleep_step;
                        }
                    }
                }
            };
            let local_port = listener
                .local_addr()
                .map(|a| a.port())
                .unwrap_or(sock_addr.port());
            listener_port.store(local_port, Ordering::SeqCst);
            println!(
                "[cpu-adjust] Read-only telemetry & status API listening on http://{}",
                SocketAddr::new(sock_addr.ip(), local_port)
            );
            run_listener_accept_loop(listener, local_port, server_state, listener_shutdown);
        })
    {
        let msg = format!("Failed to spawn HTTP listener thread: {}", e);
        eprintln!("[cpu-adjust] Error: {}", msg);
        return Err(msg);
    }

    Ok(DaemonServiceHandle {
        state,
        bind_ip: sock_addr.ip(),
        bound_port,
        shutdown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smu::cmd::RSMU_SET_TCTL_MAX;
    use crate::smu::test_support::{populate_fake_sysfs, unique_temp_dir};
    use crate::smu::CODENAME_RAPHAEL;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn bump_file_mtime(path: &Path, secs_offset: u64) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let t = UNIX_EPOCH + Duration::from_secs(1_800_000_000 + secs_offset);
        f.set_times(std::fs::FileTimes::new().set_modified(t))
            .unwrap();
    }

    #[test]
    fn test_validate_loopback_bind_addr() {
        assert!(validate_loopback_bind_addr("127.0.0.1:11988").is_ok());
        assert!(validate_loopback_bind_addr("[::1]:11988").is_ok());

        let err_127_2 = validate_loopback_bind_addr("127.0.0.2:11988").unwrap_err();
        assert!(err_127_2.contains("127.0.0.1 or ::1"), "got: {}", err_127_2);

        let err_any = validate_loopback_bind_addr("0.0.0.0:11988").unwrap_err();
        assert!(err_any.contains("non-localhost"), "got: {}", err_any);

        let err_v6_any = validate_loopback_bind_addr("[::]:11988").unwrap_err();
        assert!(err_v6_any.contains("non-localhost"), "got: {}", err_v6_any);

        let err_lan = validate_loopback_bind_addr("192.168.1.50:11988").unwrap_err();
        assert!(err_lan.contains("non-localhost"), "got: {}", err_lan);

        let err_bad = validate_loopback_bind_addr("not-an-addr").unwrap_err();
        assert!(err_bad.contains("Invalid bind address"), "got: {}", err_bad);
    }

    #[test]
    fn test_is_trusted_request_host_origin_and_peer() {
        let lo4 = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
        let lo6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let port = 11988;

        // Valid loopback hosts without Origin
        assert!(is_trusted_request(lo4, port, Some("127.0.0.1:11988"), None).is_ok());
        assert!(is_trusted_request(lo4, port, Some("localhost:11988"), None).is_ok());
        assert!(is_trusted_request(lo6, port, Some("[::1]:11988"), None).is_ok());

        // Valid loopback hosts with valid Origin
        assert!(is_trusted_request(
            lo4,
            port,
            Some("127.0.0.1:11988"),
            Some("http://127.0.0.1:11988")
        )
        .is_ok());
        assert!(is_trusted_request(
            lo4,
            port,
            Some("localhost:11988"),
            Some("http://localhost:11988")
        )
        .is_ok());
        assert!(
            is_trusted_request(lo6, port, Some("[::1]:11988"), Some("http://[::1]:11988")).is_ok()
        );

        // Non-loopback peer IP rejected
        assert!(is_trusted_request(lan, port, Some("127.0.0.1:11988"), None).is_err());

        // Missing or DNS-rebound Host header rejected
        assert!(is_trusted_request(lo4, port, None, None).is_err());
        assert!(is_trusted_request(lo4, port, Some("evil.example.com:11988"), None).is_err());
        assert!(is_trusted_request(lo4, port, Some("127.0.0.1"), None).is_err());
        assert!(is_trusted_request(lo4, port, Some("127.0.0.1:9999"), None).is_err());

        // Untrusted Origin header rejected
        assert!(
            is_trusted_request(lo4, port, Some("127.0.0.1:11988"), Some("http://evil.com"))
                .is_err()
        );
        assert!(is_trusted_request(
            lo4,
            port,
            Some("127.0.0.1:11988"),
            Some("https://127.0.0.1:11988")
        )
        .is_err());
        assert!(is_trusted_request(lo4, port, Some("127.0.0.1:11988"), Some("null")).is_err());
    }

    #[test]
    fn test_route_handling_and_http_security_over_loopback() {
        let root = unique_temp_dir("http_server");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");

        let mut cfg = CpuAdjustConfig::default();
        cfg.tctl_max_c = Some(88);
        cfg.save_to_path(&cfg_path).unwrap();
        let init_mtime = file_mtime(&cfg_path);

        let handle =
            start_daemon_background_services("127.0.0.1:0", smu, &cfg_path, cfg, init_mtime, None)
                .expect("start_daemon_background_services");

        let port = handle.wait_for_bound_port(Duration::from_secs(2));
        assert!(port > 0, "daemon HTTP listener should bind ephemeral port");

        let (st_ok, _, body_ok) = handle_api_request("GET", "/api/status", &handle);
        assert_eq!(st_ok, "200 OK");
        let json_str = String::from_utf8(body_ok).unwrap();
        assert!(json_str.contains("\"apply_status\":\"ok\""));

        let (st_post, _, _) = handle_api_request("POST", "/api/apply", &handle);
        assert_eq!(st_post, "405 Method Not Allowed");

        let (st_root, _, _) = handle_api_request("GET", "/", &handle);
        assert_eq!(st_root, "404 Not Found");
    }

    #[test]
    fn test_daemon_bind_retry_and_16_client_connection_cap() {
        let root = unique_temp_dir("bind_retry_and_cap");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");

        let mut cfg = CpuAdjustConfig::default();
        cfg.tctl_max_c = Some(86);
        cfg.save_to_path(&cfg_path).unwrap();
        let init_mtime = file_mtime(&cfg_path);

        // 1. Pre-bind a port on 127.0.0.1 so the daemon's initial bind attempt fails.
        let blocker = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = blocker.local_addr().unwrap().port();
        let bind_addr = format!("127.0.0.1:{}", port);

        let handle = start_daemon_background_services(
            &bind_addr,
            smu.clone(),
            &cfg_path,
            cfg,
            init_mtime,
            None,
        )
        .expect("daemon must not exit when port is initially occupied");

        // Even while the HTTP port is occupied, the initial config must already be applied to the SMU.
        assert!(
            smu.recorded_commands()
                .iter()
                .any(|(_, cmd, args)| *cmd == RSMU_SET_TCTL_MAX && args[0] == 86),
            "daemon must apply config even before HTTP bind succeeds"
        );
        assert_eq!(handle.bound_port.load(Ordering::SeqCst), 0);

        // Release the pre-bound port -> daemon listener thread retries and binds within the retry window.
        drop(blocker);
        let bound = handle.wait_for_bound_port(Duration::from_secs(2));
        assert_eq!(bound, port, "daemon should bind port after blocker drops");

        // 2. Test the 16-connection concurrency cap (MAX_CONCURRENT_HTTP_CLIENTS = 16).
        let mut held_streams = Vec::with_capacity(MAX_CONCURRENT_HTTP_CLIENTS);
        for _ in 0..MAX_CONCURRENT_HTTP_CLIENTS {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            // Send incomplete request line without \r\n\r\n so the handler stays busy reading.
            s.write_all(b"GET /api/status HTTP/1.1\r\n").unwrap();
            held_streams.push(s);
        }
        thread::sleep(Duration::from_millis(60));

        // 17th concurrent client should be immediately dropped by the accept loop.
        let mut s17 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = s17.set_read_timeout(Some(Duration::from_millis(250)));
        let _ = s17.write_all(
            format!(
                "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                port
            )
            .as_bytes(),
        );
        let mut resp17 = String::new();
        let _ = s17.read_to_string(&mut resp17);
        assert!(
            resp17.is_empty(),
            "17th concurrent client should be shed without HTTP response, got: {}",
            resp17
        );

        // Release the 16 held clients and verify the 18th request succeeds with 200 OK.
        drop(held_streams);
        thread::sleep(Duration::from_millis(60));

        let mut s18 = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = s18.set_read_timeout(Some(Duration::from_millis(500)));
        s18.write_all(
            format!(
                "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                port
            )
            .as_bytes(),
        )
        .unwrap();
        let mut resp18 = String::new();
        s18.read_to_string(&mut resp18).unwrap();
        assert!(resp18.starts_with("HTTP/1.1 200 OK"), "got: {}", resp18);
    }

    #[test]
    fn test_live_socket_host_origin_method_and_413_oversized_request() {
        let root = unique_temp_dir("socket_enforcement");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");
        let cfg = CpuAdjustConfig::default();
        cfg.save_to_path(&cfg_path).unwrap();

        let handle = start_daemon_background_services(
            "127.0.0.1:0",
            smu,
            &cfg_path,
            cfg,
            file_mtime(&cfg_path),
            None,
        )
        .unwrap();
        let port = handle.wait_for_bound_port(Duration::from_secs(2));
        assert!(port > 0);

        let send_raw = |raw_req: &str| -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let _ = s.write_all(raw_req.as_bytes());
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            resp
        };

        // 1. Valid GET /api/status -> 200 OK and no CORS headers
        let r1 = send_raw(&format!(
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
            port
        ));
        assert!(r1.starts_with("HTTP/1.1 200 OK"), "got: {}", r1);
        assert!(!r1
            .to_ascii_lowercase()
            .contains(concat!("access-", "control")));

        // 2. Bad Host header -> 403 Forbidden
        let r2 = send_raw("GET /api/status HTTP/1.1\r\nHost: attacker.dns-rebind.com\r\n\r\n");
        assert!(r2.starts_with("HTTP/1.1 403 Forbidden"), "got: {}", r2);

        // 3. Bad Origin header -> 403 Forbidden
        let r3 = send_raw(&format!(
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: http://evil.example\r\n\r\n",
            port
        ));
        assert!(r3.starts_with("HTTP/1.1 403 Forbidden"), "got: {}", r3);

        // 4. POST request -> 405 Method Not Allowed
        let r4 = send_raw(&format!(
            "POST /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 2\r\n\r\n{{}}",
            port
        ));
        assert!(
            r4.starts_with("HTTP/1.1 405 Method Not Allowed"),
            "got: {}",
            r4
        );

        // 5. Oversized request (> 8192 bytes without \r\n\r\n) -> 413 Payload Too Large
        let big_hdr = format!(
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Big: {}",
            port,
            "A".repeat(9000)
        );
        let r5 = send_raw(&big_hdr);
        assert!(
            r5.starts_with("HTTP/1.1 413 Payload Too Large"),
            "got: {}",
            r5
        );
    }

    #[test]
    fn test_listener_uid_check_on_fake_proc_net_tcp() {
        let root = unique_temp_dir("proc_net_tcp_uid");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");
        let mut cfg = CpuAdjustConfig::default();
        cfg.tctl_max_c = Some(85);
        cfg.save_to_path(&cfg_path).unwrap();

        let handle = start_daemon_background_services(
            "127.0.0.1:0",
            smu.clone(),
            &cfg_path,
            cfg,
            file_mtime(&cfg_path),
            None,
        )
        .unwrap();
        let port = handle.wait_for_bound_port(Duration::from_secs(2));
        assert!(port > 0);

        let proc_net = root.join("proc/net");
        std::fs::create_dir_all(&proc_net).unwrap();
        let port_hex = format!("{:04X}", port);

        // 0. Direct test of verify_connected_peer_uid_from_proc on exact ESTABLISHED (01) tuple
        let client_sa: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        let server_sa: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
        let cli_port_hex = format!("{:04X}", 54321u16);
        let tcp_est_non_root = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:{} 0100007F:{} 01 00000000:00000000 00:00000000 00000000  1000        0 12345 1 0000000000000000 100 0 0 10 0\n",
            port_hex, cli_port_hex
        );
        std::fs::write(proc_net.join("tcp"), &tcp_est_non_root).unwrap();
        assert_eq!(
            verify_connected_peer_uid_from_proc(&root.join("proc"), client_sa, server_sa),
            ListenerUidCheck::NonRootOwned { port, uid: 1000 }
        );

        let tcp_est_root = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:{} 0100007F:{} 01 00000000:00000000 00:00000000 00000000     0        0 12345 1 0000000000000000 100 0 0 10 0\n",
            port_hex, cli_port_hex
        );
        std::fs::write(proc_net.join("tcp"), &tcp_est_root).unwrap();
        assert_eq!(
            verify_connected_peer_uid_from_proc(&root.join("proc"), client_sa, server_sa),
            ListenerUidCheck::RootOwned
        );

        // 1. Fake /proc/net/tcp reports uid 1000 (non-root) holding 127.0.0.1:<port>
        let tcp_non_root = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:{} 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12345 1 0000000000000000 100 0 0 10 0\n",
            port_hex
        );
        std::fs::write(proc_net.join("tcp"), &tcp_non_root).unwrap();

        let addr_str = format!("127.0.0.1:{}", port);
        let client = BackendClient::new(&addr_str, smu.clone(), &cfg_path);
        assert!(
            client.fetch_daemon_snapshot().is_none(),
            "non-root listener must not be trusted"
        );
        let snap_untrusted = client.fetch_snapshot();
        assert!(!snap_untrusted.from_daemon);
        assert_eq!(snap_untrusted.apply_status, "error");
        let expected_prefix = format!("port {} is held by a non-root process", port);
        assert!(
            snap_untrusted
                .apply_errors
                .iter()
                .any(|e| e.starts_with(&expected_prefix)),
            "expected '{}' in {:?}",
            expected_prefix,
            snap_untrusted.apply_errors
        );

        // 2. Fake /proc/net/tcp reports uid 0 (root) on 127.0.0.1:<port>, WHILE /proc/net/tcp6 has an
        //    unprivileged uid 1000 listener on [::1]:<port> (#3: IPv6 squatter must NOT poison IPv4 daemon!).
        let tcp_root = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:{} 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 12345 1 0000000000000000 100 0 0 10 0\n",
            port_hex
        );
        let tcp6_poison = format!(
            "  sl  local_address                         rem_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000000000000000000001000000:{} 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 99999 1 0000000000000000 100 0 0 10 0\n",
            port_hex
        );
        std::fs::write(proc_net.join("tcp"), &tcp_root).unwrap();
        std::fs::write(proc_net.join("tcp6"), &tcp6_poison).unwrap();

        let snap_trusted = client
            .fetch_daemon_snapshot()
            .expect("root IPv4 listener must be trusted even when [::1] is held by uid 1000");
        assert!(snap_trusted.from_daemon);
        assert_eq!(snap_trusted.apply_status, "ok");

        // 3. Non-localhost CPU_ADJUST_ADDR is rejected client-side without connecting (#4).
        let bad_client = BackendClient::new("127.0.0.2:11988", smu, &cfg_path);
        assert!(bad_client.fetch_daemon_snapshot().is_none());
        assert!(bad_client
            .untrusted_listener_error()
            .unwrap_or_default()
            .contains("127.0.0.1 or ::1"));
    }

    #[test]
    fn test_daemon_end_to_end_watcher_sanitized_errors_symlink_fifo_oversized_and_retry() {
        let root = unique_temp_dir("daemon_e2e");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");

        let mut cfg = CpuAdjustConfig::default();
        cfg.tctl_max_c = Some(88);
        cfg.core_offsets = vec![-10, -12, -15, -15, -10, -15, -10, -15];
        cfg.save_to_path(&cfg_path).unwrap();
        bump_file_mtime(&cfg_path, 1);

        let (loaded_cfg, _, init_mtime) =
            CpuAdjustConfig::load_from_path_for_daemon(&cfg_path).unwrap();
        let state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
            smu.clone(),
            cfg_path.clone(),
            loaded_cfg,
            init_mtime,
            true,
            None,
        )));
        {
            let mut st = state.lock().unwrap();
            st.apply_current_config();
            let _ = st.collect_snapshot(true);
        }

        // Verify startup applied once and recorded mtime
        let snap1 = {
            let mut st = state.lock().unwrap();
            st.get_cached_snapshot()
        };
        assert_eq!(snap1.apply_status, "ok");
        assert!(snap1.applied_config_mtime_ms > 0);
        assert_eq!(snap1.applied_config_mtime_ms, snap1.config_mtime_ms);
        assert_eq!(snap1.config.tctl_max_c, Some(88));
        assert!(smu
            .recorded_commands()
            .iter()
            .any(|(_, cmd, args)| *cmd == RSMU_SET_TCTL_MAX && args[0] == 88));

        let kv = snapshot_to_kv(&snap1);
        let parsed = parse_kv_to_snapshot(&kv).expect("should parse kv");
        assert_eq!(parsed.cores.len(), 8);
        assert_eq!(parsed.config, snap1.config);

        // 1. Write a new valid config -> watcher applies -> status shows new applied mtime and SMU + sysfs writes (#56)
        smu.clear_recorded_commands();
        CpuAdjustConfig::update_file(&cfg_path, |c| {
            c.tctl_max_c = Some(82);
            c.pstate_governor = Some("performance".to_string());
            Ok(())
        })
        .unwrap();
        bump_file_mtime(&cfg_path, 2);
        let snap2 = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap2.apply_status, "ok");
        assert_eq!(snap2.config.tctl_max_c, Some(82));
        assert!(snap2.applied_config_mtime_ms > snap1.applied_config_mtime_ms);
        assert_eq!(snap2.applied_config_mtime_ms, snap2.config_mtime_ms);
        assert!(
            smu.recorded_commands()
                .iter()
                .any(|(_, cmd, args)| *cmd == RSMU_SET_TCTL_MAX && args[0] == 82),
            "reload must send RSMU_SET_TCTL_MAX(82) to fake SMU"
        );
        let gov_now =
            std::fs::read_to_string(smu.cpu_dir.join("cpufreq/policy0/scaling_governor")).unwrap();
        assert_eq!(gov_now.trim(), "performance");

        // 2. Write an invalid config with secret text -> not applied, previous config retained,
        //    and error reported WITHOUT raw line text or secret values
        std::fs::write(
            &cfg_path,
            "tctl_max_c = 999\n# TOP_SECRET_TOKEN_XYZ\npstate_epp = \"SUPER_SECRET_VALUE\"\n",
        )
        .unwrap();
        bump_file_mtime(&cfg_path, 3);
        let snap_bad = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_bad.apply_status, "error");
        assert!(!snap_bad.apply_errors.is_empty());
        assert_eq!(snap_bad.config.tctl_max_c, Some(82));
        for err in &snap_bad.apply_errors {
            assert!(!err.contains("999"), "leaked raw value in error: {}", err);
            assert!(
                !err.contains("TOP_SECRET_TOKEN_XYZ"),
                "leaked raw line in error: {}",
                err
            );
            assert!(
                !err.contains("SUPER_SECRET_VALUE"),
                "leaked raw value in error: {}",
                err
            );
        }

        // 3. Subsequent valid config restores ok status
        std::fs::write(&cfg_path, "tctl_max_c = 84\n").unwrap();
        bump_file_mtime(&cfg_path, 4);
        let snap_recovered = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_recovered.apply_status, "ok");
        assert!(snap_recovered.apply_errors.is_empty());
        assert_eq!(snap_recovered.config.tctl_max_c, Some(84));

        // 4. Oversized config (> 64 KiB) is refused
        let oversized = format!("tctl_max_c = 85\n# {}\n", "X".repeat(70 * 1024));
        std::fs::write(&cfg_path, oversized).unwrap();
        bump_file_mtime(&cfg_path, 5);
        let snap_big = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_big.apply_status, "error");
        assert_eq!(snap_big.config.tctl_max_c, Some(84));

        // 5. Symlink at config.toml is refused by the daemon watcher and surfaces in apply_status (#57)
        std::fs::remove_file(&cfg_path).unwrap();
        let target_path = root.join("target.toml");
        std::fs::write(&target_path, "tctl_max_c = 75\n").unwrap();
        std::os::unix::fs::symlink(&target_path, &cfg_path).unwrap();
        let snap_sym = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_sym.apply_status, "error");
        assert!(
            snap_sym
                .apply_errors
                .iter()
                .any(|e| e.contains("not a regular file")),
            "expected non-regular file error in {:?}",
            snap_sym.apply_errors
        );
        assert_eq!(snap_sym.config.tctl_max_c, Some(84));

        // 6. FIFO at config.toml is refused immediately without blocking and surfaces in apply_status (#57, #65)
        std::fs::remove_file(&cfg_path).unwrap();
        extern "C" {
            fn mkfifo(pathname: *const std::os::raw::c_char, mode: u32) -> std::os::raw::c_int;
        }
        let c_fifo = std::ffi::CString::new(cfg_path.to_string_lossy().as_bytes()).unwrap();
        let fifo_rc = unsafe { mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(fifo_rc, 0, "mkfifo must succeed in temp dir");
        let snap_fifo = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_fifo.apply_status, "error");
        assert!(
            snap_fifo
                .apply_errors
                .iter()
                .any(|e| e.contains("not a regular file")),
            "expected non-regular file error for FIFO in {:?}",
            snap_fifo.apply_errors
        );
        assert_eq!(snap_fifo.config.tctl_max_c, Some(84));

        // 6b. Zero-length empty file is treated as transient incomplete write (retries next tick; reports after >5s) (#16)
        std::fs::remove_file(&cfg_path).unwrap();
        std::fs::write(&cfg_path, "tctl_max_c = 84\n").unwrap();
        bump_file_mtime(&cfg_path, 6);
        let snap_pre_empty = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_pre_empty.apply_status, "ok");

        std::fs::write(&cfg_path, "").unwrap();
        bump_file_mtime(&cfg_path, 7);
        let snap_empty_initial = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(
            snap_empty_initial.apply_status, "ok",
            "brief empty file during writer update should not immediately report error"
        );
        assert_eq!(snap_empty_initial.config.tctl_max_c, Some(84));
        {
            let mut st = state.lock().unwrap();
            st.empty_file_since_ms = Some(now_ms().saturating_sub(6_000));
        }
        let snap_empty_persisted = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_empty_persisted.apply_status, "error");
        assert!(snap_empty_persisted
            .apply_errors
            .iter()
            .any(|e| e.contains("empty")));

        // 7. Hardware/driver apply error retries when driver reappears and sends SMU command (#56)
        std::fs::write(&cfg_path, "tctl_max_c = 80\n").unwrap();
        bump_file_mtime(&cfg_path, 8);
        let ver_path = smu.base_dir.join("drv_version");
        let saved_ver = std::fs::read(&ver_path).unwrap();
        std::fs::remove_file(&ver_path).unwrap();

        smu.clear_recorded_commands();
        let snap_drv_missing = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_drv_missing.apply_status, "error");
        assert!(smu.recorded_commands().is_empty());

        // Restore driver drv_version file -> next tick detects driver_appeared and retries apply!
        std::fs::write(&ver_path, &saved_ver).unwrap();
        let snap_drv_restored = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(
            snap_drv_restored.apply_status, "ok",
            "daemon should auto-retry when driver appears: {:?}",
            snap_drv_restored.apply_errors
        );
        assert!(
            smu.recorded_commands()
                .iter()
                .any(|(_, cmd, args)| *cmd == RSMU_SET_TCTL_MAX && args[0] == 80),
            "expected RSMU_SET_TCTL_MAX(80) after driver reappeared, got {:?}",
            smu.recorded_commands()
        );
    }

    #[test]
    fn test_daemon_startup_without_driver_auto_applies_when_driver_appears() {
        // Design Decision 1 (findings #5, #13, #19, #37, #48, #54):
        // When ryzen_smu is absent at daemon startup, config_parse_error must stay false and
        // the config must be applied automatically as soon as ryzen_smu appears.
        let root = unique_temp_dir("startup_no_driver");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");

        let mut cfg = CpuAdjustConfig::default();
        cfg.tctl_max_c = Some(79);
        cfg.all_core_offset = Some(-12);
        cfg.save_to_path(&cfg_path).unwrap();

        // Remove drv_version before starting the daemon so ryzen_smu is absent at startup.
        let ver_path = smu.base_dir.join("drv_version");
        let saved_ver = std::fs::read(&ver_path).unwrap();
        std::fs::remove_file(&ver_path).unwrap();
        smu.clear_recorded_commands();

        let (loaded_cfg, _, init_mtime) =
            CpuAdjustConfig::load_from_path_for_daemon(&cfg_path).unwrap();
        let handle = start_daemon_background_services(
            "127.0.0.1:0",
            smu.clone(),
            &cfg_path,
            loaded_cfg,
            init_mtime,
            None,
        )
        .unwrap();

        {
            let st = handle.lock().unwrap();
            assert_eq!(st.apply_status, "error");
            assert!(
                !st.config_parse_error,
                "missing driver at startup must NOT set config_parse_error"
            );
            assert!(st.next_retry_at_ms > 0);
        }

        // Now ryzen_smu loads (drv_version appears) -> next worker step applies the config to fake SMU!
        std::fs::write(&ver_path, &saved_ver).unwrap();
        let snap = DaemonSharedState::step_unlocked(&handle, false);
        assert_eq!(
            snap.apply_status, "ok",
            "startup config should apply once driver appears: {:?}",
            snap.apply_errors
        );
        assert!(
            smu.recorded_commands()
                .iter()
                .any(|(_, cmd, args)| *cmd == RSMU_SET_TCTL_MAX && args[0] == 79),
            "expected RSMU_SET_TCTL_MAX(79) after driver appeared, got {:?}",
            smu.recorded_commands()
        );
    }

    #[test]
    fn test_drift_never_blind_writes_all_core_on_failed_readback_and_handles_clamped_limits() {
        // Round 4 Fixes 1, 2, 3 (findings #2, #3, #4, #5, #13, #14):
        // 1. On a 1x8 CPU with `all_core_offset = -25` + sparse `core_3 = -5`, if one 0xD5 readback fails
        //    during a drift tick, the daemon must NOT call `SetAllDldoPsmMargin` (0x07 / 0x36).
        // 2. With `all_core_offset = -15` + short dense `core_offsets = [-5, -5]`, `apply_config` sets
        //    cores 0..1 to -5 and cores 2..7 to -15, so the subsequent drift tick sees zero drift.
        // 3. When firmware clamps `ppt_limit_w = 200` to `142 W`, status reports the clamp warning
        //    ("PPT clamped by firmware to 142 W") and subsequent drift ticks do NOT re-apply in a loop.
        use crate::smu::cmd::{
            MP1_SET_ALL_DLDO_PSM_MARGIN, RSMU_SET_ALL_DLDO_PSM_MARGIN, RSMU_SET_PPT_FAST_LIMIT,
        };

        let root = unique_temp_dir("drift_and_clamp");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");

        let mut cfg = CpuAdjustConfig::default();
        cfg.poll_interval_secs = 5;
        cfg.all_core_offset = Some(-25);
        cfg.sparse_core_offsets.insert(3, -5);
        cfg.save_to_path(&cfg_path).unwrap();

        let state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
            smu.clone(),
            cfg_path.clone(),
            CpuAdjustConfig::default(),
            None,
            true,
            None,
        )));

        // Initial apply via step_unlocked
        let snap1 = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap1.apply_status, "ok");
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![-25, -25, -25, -5, -25, -25, -25, -25]
        );

        // Inject a 0xD5 readback failure on core 2 and trigger a drift check (#2, #13)
        smu.set_fail_d5_target(0, 2, true);
        smu.clear_recorded_commands();
        {
            let mut st = state.lock().unwrap();
            st.last_drift_check_ms = now_ms().saturating_sub(10_000);
        }
        let snap_failed_rb = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_failed_rb.apply_status, "ok");
        let cmds = smu.recorded_commands();
        assert!(
            !cmds.iter().any(|(_, op, _)| {
                *op == RSMU_SET_ALL_DLDO_PSM_MARGIN || *op == MP1_SET_ALL_DLDO_PSM_MARGIN
            }),
            "must NEVER send SetAllDldoPsmMargin when 0xD5 readback fails on a 1x8 CPU, got: {:?}",
            cmds
        );
        smu.set_fail_d5_target(0, 2, false);
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap()[3],
            -5,
            "core 3 backoff must not be overwritten by all-core -25"
        );

        // Test `all_core_offset = -15` + `core_offsets = [-5, -5]` convergence across drift check (#3, #5, #14)
        std::fs::write(
            &cfg_path,
            "poll_interval_secs = 5\nall_core_offset = -15\ncore_offsets = [-5, -5]\n",
        )
        .unwrap();
        bump_file_mtime(&cfg_path, 2);
        let snap_mixed = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_mixed.apply_status, "ok");
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![-5, -5, -15, -15, -15, -15, -15, -15]
        );
        smu.clear_recorded_commands();
        {
            let mut st = state.lock().unwrap();
            st.last_drift_check_ms = now_ms().saturating_sub(10_000);
        }
        let snap_mixed_drift = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_mixed_drift.apply_status, "ok");
        assert!(
            !smu.recorded_commands()
                .iter()
                .any(|(_, op, _)| *op == RSMU_SET_ALL_DLDO_PSM_MARGIN),
            "mixed all_core_offset + short core_offsets must not trigger drift re-apply"
        );

        // Test firmware PPT clamp baseline and status warning (#4)
        smu.set_mock_ppt_clamp(Some(142));
        std::fs::write(&cfg_path, "poll_interval_secs = 5\nppt_limit_w = 200\n").unwrap();
        bump_file_mtime(&cfg_path, 4);
        let snap_clamped = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_clamped.apply_status, "ok");
        assert!(
            snap_clamped
                .apply_errors
                .iter()
                .any(|e| e.contains("PPT clamped by firmware to 142 W")),
            "expected PPT clamp warning in apply_errors, got: {:?}",
            snap_clamped.apply_errors
        );
        let (code, summary) = snap_clamped.apply_state_summary(snap_clamped.config_mtime_ms);
        assert_eq!(code, "ok");
        assert!(
            summary.contains("PPT clamped by firmware to 142 W"),
            "expected clamp warning in apply_state_summary, got: {}",
            summary
        );

        // Subsequent drift check must NOT re-apply when PM table stays at the clamped 142 W baseline
        smu.clear_recorded_commands();
        {
            let mut st = state.lock().unwrap();
            st.last_drift_check_ms = now_ms().saturating_sub(10_000);
        }
        let snap_clamped_drift = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_clamped_drift.apply_status, "ok");
        assert!(
            !smu.recorded_commands()
                .iter()
                .any(|(_, op, _)| *op == RSMU_SET_PPT_FAST_LIMIT),
            "clamped PPT limit must not cause drift re-apply loop"
        );
    }

    #[test]
    fn test_boot_baseline_capture_and_unset_restoration_over_fake_smu() {
        // Round 5 Fix 1 (finding #1):
        // 1. Apply all-core -30 and then unset -> baseline (0) is restored for every core.
        // 2. Per-core unset restores just that core to baseline while keeping other cores managed.
        // 3. A limit unset (PPT / TctlMax) restores the boot baseline limit (142W / 95°C).
        // 4. A daemon restart reuses `/run/cpu-adjust/boot_baseline` without re-capturing modified values.
        // 5. A corrupt baseline file is treated as "no baseline" without re-capturing, and status
        //    reports "stops managing; current value stays active until reboot".
        let root = unique_temp_dir("boot_baseline_unset");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");

        // Start daemon with all-core -30, TctlMax 85°C, PPT 105W
        std::fs::write(
            &cfg_path,
            "poll_interval_secs = 5\ntctl_max_c = 85\nppt_limit_w = 105\nall_core_offset = -30\n",
        )
        .unwrap();
        bump_file_mtime(&cfg_path, 1);

        let state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
            smu.clone(),
            cfg_path.clone(),
            CpuAdjustConfig::default(),
            None,
            true,
            None,
        )));

        let snap1 = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap1.apply_status, "ok");
        assert!(snap1.boot_baseline_co_available);
        assert!(snap1.boot_baseline_limits_available);
        assert!(
            smu.boot_baseline_path.exists(),
            "boot_baseline file must be created before first apply"
        );
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![-30; 8]
        );
        let pm1 = snap1.pm_table.as_ref().unwrap();
        assert_eq!(pm1.tctl_limit_c.round() as u32, 85);
        assert_eq!(pm1.ppt_limit_w.round() as u32, 105);

        // 1. Unset all-core CO -> baseline [0; 8] is restored for every core
        std::fs::write(
            &cfg_path,
            "poll_interval_secs = 5\ntctl_max_c = 85\nppt_limit_w = 105\n",
        )
        .unwrap();
        bump_file_mtime(&cfg_path, 2);
        let snap_unset_all = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_unset_all.apply_status, "ok");
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![0; 8],
            "unsetting all_core_offset must restore boot baseline [0; 8]"
        );

        // 2. Apply all-core -25, then unset only core 3 -> core 3 restored to 0, others stay -25
        std::fs::write(
            &cfg_path,
            "poll_interval_secs = 5\ntctl_max_c = 85\nppt_limit_w = 105\nall_core_offset = -25\n",
        )
        .unwrap();
        bump_file_mtime(&cfg_path, 3);
        let snap_reapply = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_reapply.apply_status, "ok");
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![-25; 8]
        );

        std::fs::write(
            &cfg_path,
            "poll_interval_secs = 5\ntctl_max_c = 85\nppt_limit_w = 105\n[curve_optimizer]\ncore_0 = -25\ncore_1 = -25\ncore_2 = -25\ncore_4 = -25\ncore_5 = -25\ncore_6 = -25\ncore_7 = -25\n",
        )
        .unwrap();
        bump_file_mtime(&cfg_path, 4);
        let snap_unset_c3 = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_unset_c3.apply_status, "ok");
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![-25, -25, -25, 0, -25, -25, -25, -25],
            "unsetting core 3 must restore only core 3 to boot baseline 0"
        );

        // 3. Unset limits (tctl_max_c and ppt_limit_w) -> baseline limits (95°C and 142W) are restored
        std::fs::write(
            &cfg_path,
            "poll_interval_secs = 5\n[curve_optimizer]\ncore_0 = -25\ncore_1 = -25\ncore_2 = -25\ncore_4 = -25\ncore_5 = -25\ncore_6 = -25\ncore_7 = -25\n",
        )
        .unwrap();
        bump_file_mtime(&cfg_path, 5);
        let snap_unset_lim = DaemonSharedState::step_unlocked(&state, false);
        assert_eq!(snap_unset_lim.apply_status, "ok");
        let pm_restored = snap_unset_lim.pm_table.as_ref().unwrap();
        assert_eq!(
            pm_restored.tctl_limit_c.round() as u32,
            95,
            "unsetting tctl_max_c must restore boot baseline 95°C"
        );
        assert_eq!(
            pm_restored.ppt_limit_w.round() as u32,
            142,
            "unsetting ppt_limit_w must restore boot baseline 142W"
        );

        // 4. Daemon restart while hardware has modified CO [-25, -25, -25, 0, -25, -25, -25, -25]
        //    must NOT re-capture the modified values into boot_baseline; unsetting everything after
        //    restart must still restore all cores to [0; 8].
        drop(state);
        let restarted_state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
            smu.clone(),
            cfg_path.clone(),
            CpuAdjustConfig::default(),
            None,
            true,
            None,
        )));
        let _ = DaemonSharedState::step_unlocked(&restarted_state, false);
        std::fs::write(&cfg_path, "poll_interval_secs = 5\n").unwrap();
        bump_file_mtime(&cfg_path, 6);
        let snap_after_restart_unset = DaemonSharedState::step_unlocked(&restarted_state, false);
        assert_eq!(snap_after_restart_unset.apply_status, "ok");
        assert_eq!(
            smu.verify().unwrap().get_all_core_co_margins().unwrap(),
            vec![0; 8],
            "daemon restart must reuse boot_baseline and restore [0; 8] on stock unset"
        );

        // 5. Corrupt boot_baseline -> treated as "no baseline" without re-capturing, and unsetting
        //    reports "stops managing; current value stays active until reboot"
        drop(restarted_state);
        std::fs::write(&smu.boot_baseline_path, "corrupt_baseline_file\n").unwrap();
        std::fs::write(&cfg_path, "poll_interval_secs = 5\nall_core_offset = -18\n").unwrap();
        bump_file_mtime(&cfg_path, 7);
        let corrupt_state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
            smu.clone(),
            cfg_path.clone(),
            CpuAdjustConfig::default(),
            None,
            true,
            None,
        )));
        let snap_corrupt = DaemonSharedState::step_unlocked(&corrupt_state, false);
        assert!(!snap_corrupt.boot_baseline_co_available);
        assert!(!snap_corrupt.boot_baseline_limits_available);

        std::fs::write(&cfg_path, "poll_interval_secs = 5\n").unwrap();
        bump_file_mtime(&cfg_path, 8);
        let snap_corrupt_unset = DaemonSharedState::step_unlocked(&corrupt_state, false);
        let (_, summary) =
            snap_corrupt_unset.apply_state_summary(snap_corrupt_unset.config_mtime_ms);
        assert!(
            summary.contains("stops managing; current value stays active until reboot"),
            "expected no-baseline unset warning in summary, got: {}",
            summary
        );
    }

    #[test]
    fn test_round6_boot_baseline_hw_touched_direct_apply_and_failed_readback() {
        use crate::smu::apply_config;
        use crate::smu::cmd::{RSMU_SET_ALL_DLDO_PSM_MARGIN, RSMU_SET_DLDO_PSM_MARGIN};

        // (a) `hw_touched` marker exists without a baseline -> unset produces the "until reboot"
        //     warning and no restore write
        {
            let root = unique_temp_dir("r6_hw_touched_no_baseline");
            let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
            std::fs::create_dir_all(smu.hw_touched_path.parent().unwrap()).unwrap();
            std::fs::write(&smu.hw_touched_path, "1\n").unwrap();
            assert!(!smu.boot_baseline_path.exists());

            let cfg_path = root.join("config_a.toml");
            std::fs::write(&cfg_path, "poll_interval_secs = 5\nall_core_offset = -20\n").unwrap();
            let state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
                smu.clone(),
                cfg_path.clone(),
                CpuAdjustConfig::default(),
                None,
                true,
                None,
            )));
            let snap_apply = DaemonSharedState::step_unlocked(&state, false);
            assert_eq!(snap_apply.apply_status, "ok");
            assert!(!snap_apply.boot_baseline_co_available);
            assert!(!snap_apply.boot_baseline_limits_available);
            assert!(
                !smu.boot_baseline_path.exists(),
                "must never capture baseline when hw_touched already exists without baseline"
            );
            assert_eq!(
                smu.verify().unwrap().get_all_core_co_margins().unwrap(),
                vec![-20; 8]
            );

            smu.clear_recorded_commands();
            std::fs::write(&cfg_path, "poll_interval_secs = 5\n").unwrap();
            bump_file_mtime(&cfg_path, 2);
            let snap_unset = DaemonSharedState::step_unlocked(&state, false);
            assert_eq!(snap_unset.apply_status, "ok");
            let (_, summary) = snap_unset.apply_state_summary(snap_unset.config_mtime_ms);
            assert!(
                summary.contains("stops managing; current value stays active until reboot"),
                "expected 'until reboot' warning when hw_touched exists without baseline, got: {}",
                summary
            );
            let cmds_on_unset = smu.recorded_commands();
            assert!(
                !cmds_on_unset
                    .iter()
                    .any(|(_, op, _)| *op == RSMU_SET_DLDO_PSM_MARGIN
                        || *op == RSMU_SET_ALL_DLDO_PSM_MARGIN),
                "no CO restore write may be sent when baseline is unavailable: {:?}",
                cmds_on_unset
            );
            assert_eq!(
                smu.verify().unwrap().get_all_core_co_margins().unwrap(),
                vec![-20; 8],
                "current hardware value must stay active until reboot"
            );
            let _ = std::fs::remove_dir_all(&root);
        }

        // (b) a direct-apply after the daemon applied all-core -30 -> unset through the
        //     direct-apply path restores the baseline
        {
            let root = unique_temp_dir("r6_daemon_then_direct_unset");
            let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
            let cfg_path = root.join("config_b.toml");
            std::fs::write(&cfg_path, "poll_interval_secs = 5\nall_core_offset = -30\n").unwrap();
            let state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
                smu.clone(),
                cfg_path.clone(),
                CpuAdjustConfig::default(),
                None,
                true,
                None,
            )));
            let snap = DaemonSharedState::step_unlocked(&state, false);
            assert_eq!(snap.apply_status, "ok");
            assert_eq!(
                smu.verify().unwrap().get_all_core_co_margins().unwrap(),
                vec![-30; 8]
            );
            drop(state);

            // Direct-apply unset (default config) using the shared apply_config helper
            let res = apply_config(&smu, &CpuAdjustConfig::default());
            assert!(res.is_ok(), "unexpected errors: {:?}", res.errors);
            assert!(
                res.warnings.is_empty(),
                "unexpected warnings: {:?}",
                res.warnings
            );
            assert_eq!(
                smu.verify().unwrap().get_all_core_co_margins().unwrap(),
                vec![0; 8],
                "direct-apply unset after daemon apply must restore boot baseline [0; 8]"
            );
            let _ = std::fs::remove_dir_all(&root);
        }

        // (c) all-core -30 apply where the 0xD5 readback fails -> then unset -> the baseline is
        //     restored on all cores
        {
            let root = unique_temp_dir("r6_failed_d5_readback_still_restores");
            let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
            // Capture clean boot baseline [0; 8] before injecting 0xD5 readback failure on core 2
            let _ = crate::smu::BootBaseline::ensure_before_smu_write(&smu);
            smu.set_fail_d5_target(0, 2, true);

            let mut cfg_minus30 = CpuAdjustConfig::default();
            cfg_minus30.all_core_offset = Some(-30);
            let res_failed = apply_config(&smu, &cfg_minus30);
            assert!(
                !res_failed.is_ok(),
                "all-core -30 apply must return an error when 0xD5 verification fails on core 2"
            );
            // Opcode 0x07 already wrote -30 to all cores in hardware even though 0xD5 failed on core 2
            smu.set_fail_d5_target(0, 2, false);
            assert_eq!(
                smu.verify().unwrap().get_all_core_co_margins().unwrap(),
                vec![-30; 8]
            );

            // Now unset -> conservative bookkeeping must restore all 8 cores to [0; 8]
            let res_unset = apply_config(&smu, &CpuAdjustConfig::default());
            assert!(res_unset.is_ok(), "unset failed: {:?}", res_unset.errors);
            assert!(res_unset.warnings.is_empty());
            assert_eq!(
                smu.verify().unwrap().get_all_core_co_margins().unwrap(),
                vec![0; 8],
                "unset after failed 0xD5 verification must still restore baseline [0; 8] on all cores"
            );
            let _ = std::fs::remove_dir_all(&root);
        }

        // (d) the first applier of the boot (direct-apply) captures the baseline before writing
        {
            let root = unique_temp_dir("r6_direct_apply_first_applier");
            let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
            assert!(!smu.boot_baseline_path.exists());
            assert!(!smu.hw_touched_path.exists());

            let mut cfg = CpuAdjustConfig::default();
            cfg.all_core_offset = Some(-20);
            cfg.ppt_limit_w = Some(110);
            let res = apply_config(&smu, &cfg);
            assert!(res.is_ok(), "direct apply failed: {:?}", res.errors);
            assert!(res.warnings.is_empty());
            assert!(
                smu.boot_baseline_path.exists(),
                "first direct-apply of boot must capture boot_baseline before writing"
            );
            assert!(
                smu.hw_touched_path.exists(),
                "first direct-apply of boot must create hw_touched marker"
            );
            let captured = crate::smu::BootBaseline::load_existing(&smu).expect("valid baseline");
            assert_eq!(
                captured.core_margins.as_deref(),
                Some(&[0, 0, 0, 0, 0, 0, 0, 0][..]),
                "baseline must contain pre-write [0; 8], not post-write [-20; 8]"
            );
            assert_eq!(captured.ppt_limit_w, Some(142));
            assert_eq!(
                smu.verify().unwrap().get_all_core_co_margins().unwrap(),
                vec![-20; 8]
            );

            // Unset via direct-apply restores [0; 8] and 142W
            let res_unset = apply_config(&smu, &CpuAdjustConfig::default());
            assert!(res_unset.is_ok());
            assert_eq!(
                smu.verify().unwrap().get_all_core_co_margins().unwrap(),
                vec![0; 8]
            );
            let _ = std::fs::remove_dir_all(&root);
        }

        // (e) failed capture is persisted and not retried on restart
        {
            let root = unique_temp_dir("r6_failed_capture_persisted");
            let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
            // Make all 0xD5 reads fail and remove pm_table before the first applier runs
            for core in 0..8 {
                smu.set_fail_d5_target(0, core, true);
            }
            let pm_table_path = smu.base_dir.join("pm_table");
            let pm_backup = std::fs::read(&pm_table_path).unwrap();
            std::fs::remove_file(&pm_table_path).unwrap();

            let cfg_path = root.join("config_e.toml");
            std::fs::write(&cfg_path, "poll_interval_secs = 5\nppt_limit_w = 100\n").unwrap();
            let state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
                smu.clone(),
                cfg_path.clone(),
                CpuAdjustConfig::default(),
                None,
                true,
                None,
            )));
            let snap1 = DaemonSharedState::step_unlocked(&state, false);
            assert!(
                smu.boot_baseline_path.exists(),
                "failed capture attempt must still persist boot_baseline file"
            );
            assert!(
                smu.hw_touched_path.exists(),
                "failed capture attempt must still create hw_touched marker"
            );
            assert!(!snap1.boot_baseline_co_available);
            assert!(!snap1.boot_baseline_limits_available);
            drop(state);

            // Restore working 0xD5 and pm_table, and set hardware CO to -15 so a bogus re-capture
            // on restart would record -15 instead of treating baseline as unavailable
            for core in 0..8 {
                smu.set_fail_d5_target(0, core, false);
            }
            std::fs::write(&pm_table_path, &pm_backup).unwrap();
            smu.verify().unwrap().set_all_core_co_margin(-15).unwrap();

            let restarted_state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
                smu.clone(),
                cfg_path.clone(),
                CpuAdjustConfig::default(),
                None,
                true,
                None,
            )));
            let snap_restart = DaemonSharedState::step_unlocked(&restarted_state, false);
            assert!(
                !snap_restart.boot_baseline_co_available,
                "failed capture must not be retried on restart"
            );
            assert!(
                !snap_restart.boot_baseline_limits_available,
                "failed capture must not be retried on restart"
            );
            assert!(
                crate::smu::BootBaseline::load_existing(&smu).is_none(),
                "persisted failed capture must remain unavailable after restart"
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn test_rejected_co_topology_leaves_co_untouched_and_preserves_prev() {
        use crate::smu::cmd::{
            MP1_SET_ALL_DLDO_PSM_MARGIN, RSMU_SET_ALL_DLDO_PSM_MARGIN, RSMU_SET_DLDO_PSM_MARGIN,
        };

        let root = unique_temp_dir("r6_rejected_co_topology");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let baseline = BootBaseline::ensure_before_smu_write(&smu).expect("baseline captured");
        assert_eq!(
            baseline.core_margins.as_deref(),
            Some(&[0, 0, 0, 0, 0, 0, 0, 0][..])
        );

        // 1. Apply core_2=-20 -> live core 2 = -20.
        let mut cfg1 = CpuAdjustConfig::default();
        cfg1.sparse_core_offsets.insert(2, -20);
        let (res1, last1) = apply_config_with_baseline(&smu, &cfg1, None, Some(&baseline));
        assert!(res1.is_ok(), "apply cfg1 failed: {:?}", res1.errors);
        let live1 = smu.verify().unwrap().get_all_core_co_margins().unwrap();
        assert_eq!(live1[2], -20, "live core 2 must be -20");
        for i in [0, 1, 3, 4, 5, 6, 7] {
            assert_eq!(live1[i], 0);
        }
        let last1_cfg = last1.expect("last_applied from apply 1");
        assert_eq!(last1_cfg.effective_core_offset(2), Some(-20));

        // 2. Apply a config with core_3=-5 and core_10=-5 -> the result has a curve_optimizer
        //    topology error, no CO opcode is sent, live is unchanged (core 2 = -20, core 3 = 0),
        //    and the returned last_applied still has core 2 = -20.
        let mut cfg2 = CpuAdjustConfig::default();
        cfg2.sparse_core_offsets.insert(3, -5);
        cfg2.sparse_core_offsets.insert(10, -5);

        smu.clear_recorded_commands();
        let (res2, last2) =
            apply_config_with_baseline(&smu, &cfg2, Some(&last1_cfg), Some(&baseline));
        assert!(
            !res2.is_ok()
                && res2
                    .errors
                    .iter()
                    .any(|e| e.starts_with("curve_optimizer:") && e.contains("core_10")),
            "expected curve_optimizer topology error for core_10, got: {:?}",
            res2.errors
        );

        let cmds = smu.recorded_commands();
        assert!(
            !cmds.iter().any(|(_, op, _)| {
                *op == RSMU_SET_DLDO_PSM_MARGIN
                    || *op == RSMU_SET_ALL_DLDO_PSM_MARGIN
                    || *op == MP1_SET_ALL_DLDO_PSM_MARGIN
            }),
            "no CO opcode must be sent when CO topology is rejected: {:?}",
            cmds
        );

        let live2 = smu.verify().unwrap().get_all_core_co_margins().unwrap();
        assert_eq!(live2[2], -20, "live core 2 must remain -20");
        assert_eq!(live2[3], 0, "live core 3 must remain untouched at 0");
        for i in [0, 1, 4, 5, 6, 7] {
            assert_eq!(live2[i], 0);
        }

        let last2_cfg = last2.expect("last_applied from apply 2");
        assert_eq!(
            last2_cfg.effective_core_offset(2),
            Some(-20),
            "returned last_applied must still have core 2 = -20"
        );
        assert_eq!(last2_cfg.effective_core_offset(3), None);
        assert_eq!(last2_cfg.effective_core_offset(10), None);

        // 3. Apply a config with no CO -> core 2 is restored to 0, and every core ends at 0.
        let cfg3 = CpuAdjustConfig::default();
        smu.clear_recorded_commands();
        let (res3, _last3) =
            apply_config_with_baseline(&smu, &cfg3, Some(&last2_cfg), Some(&baseline));
        assert!(res3.is_ok(), "apply cfg3 failed: {:?}", res3.errors);
        let live3 = smu.verify().unwrap().get_all_core_co_margins().unwrap();
        assert_eq!(
            live3,
            vec![0; 8],
            "core 2 must be restored to 0 and all cores must end at 0"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_new_cpu_detection_resets_config_to_defaults() {
        use crate::smu::CODENAME_GRANITERIDGE;

        // 1. Saved config with cpu_model = 7700X loaded on a 9900X -> reconcile_config_for_cpu
        //    must reset config.toml to BIOS defaults stamped with 9900X.
        {
            let root = unique_temp_dir("reconcile_cpu_mismatch");
            let smu_9900x = populate_fake_sysfs(&root, 12, CODENAME_GRANITERIDGE);
            let cfg_path = root.join("config.toml");

            let mut old_cfg =
                CpuAdjustConfig::default_for_cpu("AMD Ryzen 7 7700X 8-Core Processor");
            old_cfg.tctl_max_c = Some(87);
            old_cfg.ppt_limit_w = Some(130);
            old_cfg.core_offsets = vec![-15, -21, -20, -21, -12, -21, -12, -16];
            old_cfg.save_to_path(&cfg_path).unwrap();

            let loaded = CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
            let outcome = reconcile_config_for_cpu(&smu_9900x, &cfg_path, loaded);
            assert!(outcome.was_reset, "expected CPU mismatch to trigger reset");
            assert!(
                outcome
                    .notice
                    .as_deref()
                    .unwrap_or("")
                    .contains("New CPU detected"),
                "expected New CPU detected notice, got {:?}",
                outcome.notice
            );
            let expected = CpuAdjustConfig::default_for_cpu("AMD Ryzen 9 9900X 12-Core Processor");
            assert_eq!(outcome.config, expected);
            let on_disk = CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
            assert_eq!(on_disk, expected);
        }

        // 2. Legacy config (cpu_model = None) with incompatible 8-core CO loaded on 12-core 9900X
        //    -> reconcile_config_for_cpu must reset config.toml to BIOS defaults stamped with 9900X.
        {
            let root = unique_temp_dir("reconcile_legacy_incompatible");
            let smu_9900x = populate_fake_sysfs(&root, 12, CODENAME_GRANITERIDGE);
            let cfg_path = root.join("config.toml");

            let mut legacy_cfg = CpuAdjustConfig::default();
            legacy_cfg.tctl_max_c = Some(87);
            legacy_cfg.core_offsets = vec![-15, -21, -20, -21, -12, -21, -12, -16];
            legacy_cfg.save_to_path(&cfg_path).unwrap();

            let loaded = CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
            assert_eq!(loaded.cpu_model, None);
            let outcome = reconcile_config_for_cpu(&smu_9900x, &cfg_path, loaded);
            assert!(
                outcome.was_reset,
                "legacy incompatible config must reset on new CPU"
            );
            assert!(outcome
                .notice
                .as_deref()
                .unwrap_or("")
                .contains("New CPU detected"));
            let expected = CpuAdjustConfig::default_for_cpu("AMD Ryzen 9 9900X 12-Core Processor");
            assert_eq!(outcome.config, expected);
            assert_eq!(
                CpuAdjustConfig::load_from_path(&cfg_path).unwrap(),
                expected
            );
        }

        // 3. Legacy config (cpu_model = None) compatible with loaded CPU -> preserved & stamped.
        {
            let root = unique_temp_dir("reconcile_legacy_compatible");
            let smu_9900x = populate_fake_sysfs(&root, 12, CODENAME_GRANITERIDGE);
            let cfg_path = root.join("config.toml");

            let mut legacy_compat = CpuAdjustConfig::default();
            legacy_compat.tctl_max_c = Some(88);
            legacy_compat.all_core_offset = Some(-10);
            legacy_compat.save_to_path(&cfg_path).unwrap();

            let loaded = CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
            let outcome = reconcile_config_for_cpu(&smu_9900x, &cfg_path, loaded);
            assert!(
                !outcome.was_reset,
                "compatible legacy config must be preserved"
            );
            assert_eq!(outcome.notice, None);
            assert_eq!(outcome.config.tctl_max_c, Some(88));
            assert_eq!(outcome.config.all_core_offset, Some(-10));
            assert_eq!(
                outcome.config.cpu_model.as_deref(),
                Some("AMD Ryzen 9 9900X 12-Core Processor")
            );
            let on_disk = CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
            assert_eq!(on_disk, outcome.config);
        }

        // 4. DaemonSharedState::step_unlocked resets a config with mismatched cpu_model on disk
        //    without sending any foreign CPU limits/CO to SMU, and reports non-fatal notice.
        {
            let root = unique_temp_dir("daemon_step_cpu_mismatch");
            let smu_9900x = populate_fake_sysfs(&root, 12, CODENAME_GRANITERIDGE);
            let cfg_path = root.join("config.toml");

            let initial_cfg =
                CpuAdjustConfig::default_for_cpu("AMD Ryzen 9 9900X 12-Core Processor");
            initial_cfg.save_to_path(&cfg_path).unwrap();
            let state = Arc::new(Mutex::new(DaemonSharedState::new_with_mtime(
                smu_9900x.clone(),
                cfg_path.clone(),
                initial_cfg.clone(),
                file_mtime(&cfg_path),
                true,
                None,
            )));
            smu_9900x.clear_recorded_commands();

            // Place a foreign 7700X config on disk
            let mut foreign_cfg =
                CpuAdjustConfig::default_for_cpu("AMD Ryzen 7 7700X 8-Core Processor");
            foreign_cfg.tctl_max_c = Some(80);
            foreign_cfg.ppt_limit_w = Some(105);
            foreign_cfg.core_offsets = vec![-25; 8];
            foreign_cfg.save_to_path(&cfg_path).unwrap();
            bump_file_mtime(&cfg_path, 2);

            let snap = DaemonSharedState::step_unlocked(&state, false);
            assert_eq!(snap.apply_status, "ok");
            assert!(
                snap.apply_errors
                    .iter()
                    .any(|e| e.contains("New CPU detected")),
                "expected New CPU detected notice in apply_errors, got: {:?}",
                snap.apply_errors
            );
            let (code, summary) = snap.apply_state_summary(snap.config_mtime_ms);
            assert_eq!(
                code, "ok",
                "New CPU detected notice must keep status ok: {}",
                summary
            );
            assert!(summary.contains("New CPU detected"), "got: {}", summary);

            let expected = CpuAdjustConfig::default_for_cpu("AMD Ryzen 9 9900X 12-Core Processor");
            assert_eq!(snap.config, expected);
            assert_eq!(
                CpuAdjustConfig::load_from_path(&cfg_path).unwrap(),
                expected
            );
            let write_cmds: Vec<_> = smu_9900x
                .recorded_commands()
                .into_iter()
                .filter(|(_, op, _)| {
                    !matches!(
                        *op,
                        crate::smu::cmd::RSMU_GET_DLDO_PSM_MARGIN
                            | crate::smu::cmd::RSMU_GET_GFX_DLDO_PSM_MARGIN
                            | crate::smu::cmd::RSMU_GET_FIT_LIMIT_SCALAR
                    )
                })
                .collect();
            assert!(
                write_cmds.is_empty(),
                "foreign CPU config must never send SMU write commands, got: {:?}",
                write_cmds
            );

            // Verify KV round-trip preserves Granite Ridge pm_version and cfg_cpu_model
            let kv = snapshot_to_kv(&snap);
            let parsed = parse_kv_to_snapshot(&kv).unwrap();
            assert_eq!(parsed.config, expected);
            assert_eq!(
                parsed.pm_table.as_ref().map(|p| p.pm_version),
                Some(crate::smu::PM_TABLE_VERSION_GRANITE_RIDGE_2CCD)
            );
        }
    }
}
