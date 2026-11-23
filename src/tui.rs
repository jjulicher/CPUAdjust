use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::config::{config_permission_hint, ConfigUpdateError, CpuAdjustConfig};
use crate::server::{
    file_mtime_ms, paths_match, BackendClient, SystemSnapshot, DEFAULT_HTTP_ADDR,
};
use crate::smu::{
    apply_config, is_effective_root, validate_config_topology, DirectApplyLockOutcome, RyzenSmu,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    c_iflag: u32,
    c_oflag: u32,
    c_cflag: u32,
    c_lflag: u32,
    c_line: u8,
    c_cc: [u8; 32],
    c_ispeed: u32,
    c_ospeed: u32,
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const ICANON: u32 = 0x0002;
const ECHO: u32 = 0x0008;
const TCSANOW: i32 = 0;
const POLLIN: i16 = 0x0001;

extern "C" {
    fn tcgetattr(fd: i32, termios_p: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, optional_actions: i32, termios_p: *const Termios) -> i32;
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
}

struct RawTermGuard {
    orig: Termios,
    active: bool,
}

impl RawTermGuard {
    fn new() -> Self {
        unsafe {
            let mut orig: Termios = std::mem::zeroed();
            if tcgetattr(0, &mut orig) == 0 {
                let mut raw = orig;
                raw.c_lflag &= !(ICANON | ECHO);
                tcsetattr(0, TCSANOW, &raw);
                print!("\x1b[?25l");
                let _ = io::stdout().flush();
                Self { orig, active: true }
            } else {
                Self {
                    orig,
                    active: false,
                }
            }
        }
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                tcsetattr(0, TCSANOW, &self.orig);
            }
            print!("\x1b[?25h\x1b[0m\n");
            let _ = io::stdout().flush();
        }
    }
}

/// Loads the effective config to seed the TUI's staged values:
/// If the daemon watches a different file than `config_path`, loads the local `config_path`
/// directly so the user never edits values taken from the daemon's other file (#39).
fn resolve_tui_seed_config(snap: &SystemSnapshot, config_path: &Path) -> CpuAdjustConfig {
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

fn seed_staged_from_config(
    cfg: &CpuAdjustConfig,
    num_cores: usize,
) -> (Vec<Option<i16>>, Option<i16>, Option<u32>) {
    let mut staged_co = vec![None; num_cores];
    for (i, slot) in staged_co.iter_mut().enumerate() {
        *slot = cfg.effective_core_offset(i);
    }
    (staged_co, cfg.all_core_offset, cfg.tctl_max_c)
}

pub fn run_tui(smu: &RyzenSmu, config_path: &Path) -> Result<(), String> {
    let addr =
        std::env::var("CPU_ADJUST_ADDR").unwrap_or_else(|_| DEFAULT_HTTP_ADDR.to_string());
    let client = BackendClient::new(&addr, smu.clone(), config_path);
    let _guard = RawTermGuard::new();

    let mut snap = client.fetch_snapshot();
    let cpu_model = snap.cpu_name.clone();
    let num_cores = snap.cores.len().max(smu.num_cores()).max(1);
    let init_seed_cfg = resolve_tui_seed_config(&snap, config_path);
    let (mut staged_co, mut staged_all_co, mut staged_tctl) =
        seed_staged_from_config(&init_seed_cfg, num_cores);

    let row_all_core = num_cores;
    let row_tctl = num_cores + 1;
    let total_rows = num_cores + 2;
    let mut selected_row: usize = 0;
    let mut dirty_cores: BTreeSet<usize> = BTreeSet::new();
    let mut all_co_dirty = false;
    let mut co_reset_to_bios = false;
    let mut tctl_dirty = false;
    let mut pending_force_reset =
        config_path.exists() && CpuAdjustConfig::load_from_path(config_path).is_err();
    let mut last_saved_mtime = file_mtime_ms(config_path);
    let (_, init_summary) = snap.apply_state_summary(last_saved_mtime);
    let mut status_msg = if snap.from_daemon && !paths_match(&snap.config_path, config_path) {
        format!(
            "Warning: daemon watches {}, you are editing {} | Arrows/jk: select, -/+: adjust, u: BIOS unset, s/a: Save, 1-4: Presets, q: Quit",
            snap.config_path.display(),
            config_path.display()
        )
    } else {
        format!(
            "{} | Arrows/jk: select, -/+: adjust, u: BIOS unset, s/a: Save, 1-4: Presets, q: Quit",
            init_summary
        )
    };
    let mut last_refresh = Instant::now();

    loop {
        if last_refresh.elapsed() >= Duration::from_millis(1200) {
            snap = client.fetch_snapshot();
            let disk_mtime_now = file_mtime_ms(config_path);
            if disk_mtime_now > 0 {
                last_saved_mtime = disk_mtime_now;
            }
            let co_dirty = !dirty_cores.is_empty() || all_co_dirty || co_reset_to_bios;
            let waiting_on_daemon_poll = snap.from_daemon
                && paths_match(&snap.config_path, config_path)
                && last_saved_mtime > 0
                && snap.config_mtime_ms != last_saved_mtime;
            if !co_dirty && !tctl_dirty && !waiting_on_daemon_poll {
                let seed_cfg = resolve_tui_seed_config(&snap, config_path);
                let (new_co, new_all, new_tctl) = seed_staged_from_config(&seed_cfg, num_cores);
                staged_co = new_co;
                staged_all_co = new_all;
                staged_tctl = new_tctl;
            }
            if snap.from_daemon {
                if !paths_match(&snap.config_path, config_path) {
                    status_msg = format!(
                        "Warning: daemon watches {}, you are editing {}",
                        snap.config_path.display(),
                        config_path.display()
                    );
                } else {
                    let (code, summary) = snap.apply_state_summary(last_saved_mtime);
                    if code == "error" || status_msg.contains("waiting for daemon") {
                        status_msg = summary;
                    }
                }
            } else if let Some(untrusted_err) = client.untrusted_listener_error() {
                status_msg = untrusted_err;
            }
            last_refresh = Instant::now();
        }

        let co_dirty = !dirty_cores.is_empty() || all_co_dirty || co_reset_to_bios;
        let has_edits = co_dirty || tctl_dirty;
        let tctl = snap
            .board
            .tctl_c
            .or_else(|| snap.pm_table.as_ref().map(|p| p.tctl_value_c))
            .unwrap_or(0.0);
        let tccd1 = snap.board.tccd1_c.unwrap_or(tctl);
        let ppt = snap
            .pm_table
            .as_ref()
            .map(|p| p.ppt_value_w)
            .unwrap_or(0.0);
        let vcore = snap
            .pm_table
            .as_ref()
            .map(|p| p.vddcr_cpu_v)
            .filter(|&v| v > 0.1)
            .or_else(|| snap.board.vcore_mv.map(|m| m as f32 / 1000.0))
            .unwrap_or(0.0);
        let tctl_label = staged_tctl
            .map(|v| format!("{}°C", v))
            .unwrap_or_else(|| "BIOS".to_string());

        print!("\x1b[2J\x1b[H");
        println!(
            "\x1b[1;36m╔══════════════════════════════════════════════════════════════════════════════════════╗\x1b[0m"
        );
        println!(
            "\x1b[1;36m║\x1b[0m \x1b[1;37mCPUAdjust TUI — {} ({}C) SMU & Curve Optimizer Control\x1b[0m            \x1b[1;36m║\x1b[0m",
            cpu_model, num_cores
        );
        println!(
            "\x1b[1;36m╠══════════════════════════════════════════════════════════════════════════════════════╣\x1b[0m"
        );
        println!(
            "\x1b[1;36m║\x1b[0m Tctl: \x1b[1;33m{:>5.1}°C\x1b[0m (Max \x1b[33m{:>4}\x1b[0m) │ Tccd1: \x1b[32m{:>5.1}°C\x1b[0m │ PPT: \x1b[1;36m{:>5.1} W\x1b[0m │ Vcore: \x1b[35m{:>5.3} V\x1b[0m │ {:<8} \x1b[1;36m║\x1b[0m",
            tctl,
            tctl_label,
            tccd1,
            ppt,
            vcore,
            if has_edits {
                "\x1b[1;33mSTAGED\x1b[0m  "
            } else {
                "\x1b[1;32mSYNCED\x1b[0m  "
            }
        );
        println!(
            "\x1b[1;36m╠══════════════════════════════════════════════════════════════════════════════════════╣\x1b[0m"
        );
        println!(
            "\x1b[1;36m║\x1b[0m  Core    Threads  CPPC Tier                   Clock    Temp    VID    Live  Staged   \x1b[1;36m║\x1b[0m"
        );
        println!(
            "\x1b[1;36m╟──────────────────────────────────────────────────────────────────────────────────────╢\x1b[0m"
        );

        for c in &snap.cores {
            let idx = c.core_id;
            let sel = selected_row == idx;
            let prefix = if sel { "\x1b[1;36m▶\x1b[0m" } else { " " };
            let live_label = c
                .live_co_opt
                .map(|v| format!("{:>+4}", v))
                .unwrap_or_else(|| " n/a".to_string());
            let st_opt = staged_co.get(idx).copied().flatten();
            let st_label = match st_opt {
                Some(v) => format!("{:>+4}", v),
                None => "BIOS".to_string(),
            };
            let core_is_dirty = dirty_cores.contains(&idx) || all_co_dirty || co_reset_to_bios;
            let live_differs = crate::gui::state::NativeGuiState::core_live_differs_from_effective(
                c.live_co_opt,
                st_opt,
            );
            let co_col = if core_is_dirty || live_differs {
                "\x1b[1;33m"
            } else {
                "\x1b[1;32m"
            };
            println!(
                "\x1b[1;36m║\x1b[0m {} Core {}  ({:<5})  {:>3} {:<22} {:>4}MHz  {:>4.1}°C  {:.3}V  {}  {}{}\x1b[0m     \x1b[1;36m║\x1b[0m",
                prefix,
                idx,
                c.threads,
                c.cppc_ranking,
                c.tier,
                c.cur_freq_mhz,
                c.temp_c,
                c.voltage_v,
                live_label,
                co_col,
                st_label
            );
        }

        println!(
            "\x1b[1;36m╟──────────────────────────────────────────────────────────────────────────────────────╢\x1b[0m"
        );
        let sel_all = if selected_row == row_all_core {
            "\x1b[1;36m▶\x1b[0m"
        } else {
            " "
        };
        let all_label = staged_all_co
            .map(|v| format!("{:+}", v))
            .unwrap_or_else(|| "per-core/BIOS".to_string());
        println!(
            "\x1b[1;36m║\x1b[0m {} [All-Core Quick Adjust: {:<13}]         Use Left/Right (-/+) or [u] BIOS unset   \x1b[1;36m║\x1b[0m",
            sel_all, all_label
        );
        let sel_tctl = if selected_row == row_tctl {
            "\x1b[1;36m▶\x1b[0m"
        } else {
            " "
        };
        println!(
            "\x1b[1;36m║\x1b[0m {} [TctlMax Thermal Limit]                     Target: \x1b[1;33m{:>4}\x1b[0m (Safe range 45..95°C, [u] BIOS) \x1b[1;36m║\x1b[0m",
            sel_tctl, tctl_label
        );
        println!(
            "\x1b[1;36m╠══════════════════════════════════════════════════════════════════════════════════════╣\x1b[0m"
        );
        println!(
            "\x1b[1;36m║\x1b[0m Presets: [1] Daily(90°C/-10) [2] CPPC(90°C) [3] Eco(88W/75A/150A/85°C/-10) [4] Stock \x1b[1;36m║\x1b[0m"
        );
        println!(
            "\x1b[1;36m║\x1b[0m Actions: [s/a] Save Config   [u] Unset/BIOS   [r] Reload        [q] Quit TUI         \x1b[1;36m║\x1b[0m"
        );
        println!(
            "\x1b[1;36m╚══════════════════════════════════════════════════════════════════════════════════════╝\x1b[0m"
        );
        println!(" \x1b[36m{}\x1b[0m", status_msg);
        let _ = io::stdout().flush();

        let mut pfd = PollFd {
            fd: 0,
            events: POLLIN,
            revents: 0,
        };
        let ready = unsafe { poll(&mut pfd, 1, 150) };
        if ready > 0 && (pfd.revents & POLLIN) != 0 {
            let mut buf = [0u8; 8];
            let n = io::stdin().read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            match &buf[..n] {
                b"q" | b"Q" | [27] => break,
                b"j" | [27, b'[', b'B'] => {
                    selected_row = (selected_row + 1) % total_rows;
                }
                b"k" | [27, b'[', b'A'] => {
                    selected_row = if selected_row == 0 {
                        total_rows - 1
                    } else {
                        selected_row - 1
                    };
                }
                b"-" | b"h" | [27, b'[', b'D'] => {
                    if selected_row < num_cores {
                        // Design Decision 9 (#14, #38) & Fix 8 (#9): editing one core only touches that core,
                        // and preserves `co_reset_to_bios` if the user previously reset all CO to BIOS.
                        let cur = staged_co[selected_row]
                            .or_else(|| {
                                snap.cores
                                    .get(selected_row)
                                    .and_then(|c| c.live_co_opt)
                            })
                            .unwrap_or(0);
                        staged_co[selected_row] = Some((cur - 1).clamp(-50, 10));
                        dirty_cores.insert(selected_row);
                    } else if selected_row == row_all_core {
                        let base = staged_all_co
                            .or_else(|| staged_co.iter().flatten().copied().next())
                            .unwrap_or(0);
                        let next = (base - 1).clamp(-50, 10);
                        staged_all_co = Some(next);
                        staged_co.fill(Some(next));
                        all_co_dirty = true;
                        dirty_cores.clear();
                        co_reset_to_bios = false;
                    } else {
                        let base = staged_tctl
                            .or_else(|| {
                                snap.pm_table
                                    .as_ref()
                                    .filter(|p| p.tctl_limit_c > 0.0)
                                    .map(|p| (p.tctl_limit_c.round() as u32).clamp(45, 95))
                            })
                            .unwrap_or(45);
                        staged_tctl = Some(base.saturating_sub(1).clamp(45, 95));
                        tctl_dirty = true;
                    }
                }
                b"+" | b"=" | [27, b'[', b'C'] => {
                    if selected_row < num_cores {
                        let cur = staged_co[selected_row]
                            .or_else(|| {
                                snap.cores
                                    .get(selected_row)
                                    .and_then(|c| c.live_co_opt)
                            })
                            .unwrap_or(0);
                        staged_co[selected_row] = Some((cur + 1).clamp(-50, 10));
                        dirty_cores.insert(selected_row);
                    } else if selected_row == row_all_core {
                        let base = staged_all_co
                            .or_else(|| staged_co.iter().flatten().copied().next())
                            .unwrap_or(0);
                        let next = (base + 1).clamp(-50, 10);
                        staged_all_co = Some(next);
                        staged_co.fill(Some(next));
                        all_co_dirty = true;
                        dirty_cores.clear();
                        co_reset_to_bios = false;
                    } else {
                        let base = staged_tctl
                            .or_else(|| {
                                snap.pm_table
                                    .as_ref()
                                    .filter(|p| p.tctl_limit_c > 0.0)
                                    .map(|p| (p.tctl_limit_c.round() as u32).clamp(45, 95))
                            })
                            .unwrap_or(45);
                        staged_tctl = Some((base + 1).clamp(45, 95));
                        tctl_dirty = true;
                    }
                }
                b"u" | b"U" | b"b" | b"B" => {
                    if selected_row == row_tctl {
                        staged_tctl = None;
                        tctl_dirty = true;
                        status_msg = if snap.boot_baseline_limits_available {
                            "Staged TctlMax reset to BIOS default (unset)".to_string()
                        } else {
                            "Staged TctlMax unset (stops managing; current value stays active until reboot)"
                                .to_string()
                        };
                    } else if selected_row < num_cores {
                        staged_co[selected_row] = None;
                        dirty_cores.insert(selected_row);
                        if staged_all_co.is_some()
                            || (!co_reset_to_bios && snap.config.all_core_offset.is_some())
                        {
                            status_msg = if snap.boot_baseline_co_available {
                                format!(
                                    "Staged Core {} reset to BIOS default (excluded from all-core CO; saving converts remaining cores to per-core CO)",
                                    selected_row
                                )
                            } else {
                                format!(
                                    "Staged Core {} unset — stops managing; current value stays active until reboot (excluded from all-core CO; saving converts remaining cores to per-core CO)",
                                    selected_row
                                )
                            };
                        } else if snap.boot_baseline_co_available {
                            status_msg = format!(
                                "Staged Core {} Curve Optimizer reset to BIOS default (unset)",
                                selected_row
                            );
                        } else {
                            status_msg = format!(
                                "Staged Core {} Curve Optimizer unset (stops managing; current value stays active until reboot)",
                                selected_row
                            );
                        }
                    } else {
                        staged_co.fill(None);
                        staged_all_co = None;
                        dirty_cores.clear();
                        all_co_dirty = false;
                        co_reset_to_bios = true;
                        status_msg = if snap.boot_baseline_co_available {
                            "Staged all Curve Optimizer offsets reset to BIOS default (unset)"
                                .to_string()
                        } else {
                            "Staged all Curve Optimizer offsets unset (stops managing; current value stays active until reboot)"
                                .to_string()
                        };
                    }
                }
                b"r" | b"R" => {
                    dirty_cores.clear();
                    all_co_dirty = false;
                    co_reset_to_bios = false;
                    tctl_dirty = false;
                    pending_force_reset = false;
                    snap = client.fetch_snapshot();
                    let seed_cfg = resolve_tui_seed_config(&snap, config_path);
                    let (new_co, new_all, new_tctl) = seed_staged_from_config(&seed_cfg, num_cores);
                    staged_co = new_co;
                    staged_all_co = new_all;
                    staged_tctl = new_tctl;
                    status_msg = "Reloaded configuration and discarded staged edits".to_string();
                }
                b"s" | b"S" | b"a" | b"A" => {
                    let offsets_to_save = staged_co.clone();
                    let dirty_cores_snap = dirty_cores.clone();
                    let save_all_co = if all_co_dirty { staged_all_co } else { None };
                    let save_reset_co = co_reset_to_bios;
                    let save_tctl = tctl_dirty;
                    let tctl_to_save = staged_tctl;
                    let cpu_model_for_save = smu.cpu_model_name();
                    let cpu_dir_for_save = smu.cpu_dir.clone();
                    match CpuAdjustConfig::update_file_detailed(config_path, |cfg| {
                        CpuAdjustConfig::reset_if_foreign_cpu(
                            cfg,
                            &cpu_model_for_save,
                            &cpu_dir_for_save,
                        );
                        cfg.apply_staged_co_edits(
                            save_reset_co,
                            save_all_co,
                            &dirty_cores_snap,
                            &offsets_to_save,
                        );
                        if save_tctl {
                            cfg.tctl_max_c = tctl_to_save;
                        }
                        validate_config_topology(cfg, &smu.cpu_dir)?;
                        Ok(())
                    }) {
                        Ok(saved_cfg) => {
                            last_saved_mtime = file_mtime_ms(config_path);
                            dirty_cores.clear();
                            all_co_dirty = false;
                            co_reset_to_bios = false;
                            tctl_dirty = false;
                            pending_force_reset = false;
                            let (new_co, new_all, new_tctl) =
                                seed_staged_from_config(&saved_cfg, num_cores);
                            staged_co = new_co;
                            staged_all_co = new_all;
                            staged_tctl = new_tctl;
                            snap = client.fetch_snapshot();
                            if is_effective_root() {
                                match smu.acquire_direct_apply_lock() {
                                    DirectApplyLockOutcome::Acquired(direct_lock) => {
                                        let res = apply_config(smu, &saved_cfg);
                                        drop(direct_lock);
                                        client.record_direct_apply(&res);
                                        snap = client.fetch_snapshot();
                                        status_msg = if res.is_ok() {
                                            if res.warnings.is_empty() {
                                                format!(
                                                    "Saved to {} and applied directly as root",
                                                    config_path.display()
                                                )
                                            } else {
                                                format!(
                                                    "Saved to {} and applied directly as root ({})",
                                                    config_path.display(),
                                                    res.warnings.join("; ")
                                                )
                                            }
                                        } else {
                                            format!("Saved config; apply errors: {}", res.summary())
                                        };
                                    }
                                    DirectApplyLockOutcome::BusyDirectApply(reason) => {
                                        status_msg = format!(
                                            "Saved to {} ({})",
                                            config_path.display(),
                                            reason
                                        );
                                    }
                                    DirectApplyLockOutcome::DaemonRunning
                                    | DirectApplyLockOutcome::Unprivileged => {
                                        if snap.from_daemon
                                            && !paths_match(&snap.config_path, config_path)
                                        {
                                            status_msg = format!(
                                                "Warning: daemon watches {}, you are editing {}",
                                                snap.config_path.display(),
                                                config_path.display()
                                            );
                                        } else {
                                            status_msg = format!(
                                                "Saved to {} — waiting for daemon to apply...",
                                                config_path.display()
                                            );
                                        }
                                    }
                                }
                            } else if snap.from_daemon {
                                if !paths_match(&snap.config_path, config_path) {
                                    status_msg = format!(
                                        "Warning: daemon watches {}, you are editing {}",
                                        snap.config_path.display(),
                                        config_path.display()
                                    );
                                } else {
                                    status_msg = format!(
                                        "Saved to {} — waiting for daemon to apply...",
                                        config_path.display()
                                    );
                                }
                            } else {
                                status_msg = format!(
                                    "Daemon not running — changes saved to {} and will apply when the service starts",
                                    config_path.display()
                                );
                            }
                        }
                        Err(ConfigUpdateError::DamagedExistingConfig(e)) => {
                            pending_force_reset = true;
                            status_msg = format!(
                                "Config file is damaged ({}). Press '4' (Stock/BIOS) to confirm replacing it.",
                                e
                            );
                        }
                        Err(ConfigUpdateError::Other(e)) => {
                            status_msg = if e.contains("Permission denied")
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
                                    config_permission_hint(config_path)
                                }
                            } else {
                                format!("Error saving config: {}", e)
                            };
                        }
                    }
                }
                b"1" | b"2" | b"3" | b"4" => {
                    let preset = match buf[0] {
                        b'1' => "daily",
                        b'2' => "cppc_tiered",
                        b'3' => "eco_88w",
                        _ => "stock",
                    };
                    if preset == "stock" && pending_force_reset {
                        let cpu_model_for_save = smu.cpu_model_name();
                        match CpuAdjustConfig::overwrite_file_forced(config_path, |cfg| {
                            cfg.cpu_model = Some(cpu_model_for_save);
                            Ok(())
                        }) {
                            Ok(default_cfg) => {
                                last_saved_mtime = file_mtime_ms(config_path);
                                let (new_co, new_all, new_tctl) =
                                    seed_staged_from_config(&default_cfg, num_cores);
                                staged_co = new_co;
                                staged_all_co = new_all;
                                staged_tctl = new_tctl;
                                dirty_cores.clear();
                                all_co_dirty = false;
                                co_reset_to_bios = false;
                                tctl_dirty = false;
                                pending_force_reset = false;
                                snap = client.fetch_snapshot();
                                status_msg = format!(
                                    "Replaced damaged config at {} with stock defaults",
                                    config_path.display()
                                );
                            }
                            Err(e) => {
                                status_msg = if e.contains("Permission denied")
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
                                        config_permission_hint(config_path)
                                    }
                                } else {
                                    format!("Failed to replace damaged config: {}", e)
                                };
                            }
                        }
                    } else {
                        let mut preset_desc = "";
                        let cpu_model_for_save = smu.cpu_model_name();
                        let cpu_dir_for_save = smu.cpu_dir.clone();
                        match CpuAdjustConfig::update_file_detailed(config_path, |cfg| {
                            CpuAdjustConfig::reset_if_foreign_cpu(
                                cfg,
                                &cpu_model_for_save,
                                &cpu_dir_for_save,
                            );
                            preset_desc = cfg.apply_preset_from_sysfs(preset, &smu.cpu_dir)?;
                            validate_config_topology(cfg, &smu.cpu_dir)?;
                            Ok(())
                        }) {
                            Ok(saved_cfg) => {
                                last_saved_mtime = file_mtime_ms(config_path);
                                let (new_co, new_all, new_tctl) =
                                    seed_staged_from_config(&saved_cfg, num_cores);
                                staged_co = new_co;
                                staged_all_co = new_all;
                                staged_tctl = new_tctl;
                                dirty_cores.clear();
                                all_co_dirty = false;
                                co_reset_to_bios = false;
                                tctl_dirty = false;
                                pending_force_reset = false;
                                snap = client.fetch_snapshot();
                                if preset == "stock"
                                    && (!snap.boot_baseline_co_available
                                        || !snap.boot_baseline_limits_available)
                                {
                                    preset_desc =
                                        "stops managing; current value stays active until reboot";
                                }
                                if is_effective_root() {
                                    match smu.acquire_direct_apply_lock() {
                                        DirectApplyLockOutcome::Acquired(direct_lock) => {
                                            let res = apply_config(smu, &saved_cfg);
                                            drop(direct_lock);
                                            client.record_direct_apply(&res);
                                            snap = client.fetch_snapshot();
                                            status_msg = if res.is_ok() {
                                                if res.warnings.is_empty() {
                                                    format!(
                                                        "Applied preset '{}': {}",
                                                        preset, preset_desc
                                                    )
                                                } else {
                                                    format!(
                                                        "Applied preset '{}': {}",
                                                        preset,
                                                        res.warnings.join("; ")
                                                    )
                                                }
                                            } else {
                                                format!(
                                                    "Saved preset '{}'; apply errors: {}",
                                                    preset,
                                                    res.summary()
                                                )
                                            };
                                        }
                                        DirectApplyLockOutcome::BusyDirectApply(reason) => {
                                            status_msg = format!(
                                                "Saved preset '{}' ({}) — {}",
                                                preset, preset_desc, reason
                                            );
                                        }
                                        DirectApplyLockOutcome::DaemonRunning
                                        | DirectApplyLockOutcome::Unprivileged => {
                                            if snap.from_daemon
                                                && !paths_match(&snap.config_path, config_path)
                                            {
                                                status_msg = format!(
                                                    "Warning: daemon watches {}, you are editing {}",
                                                    snap.config_path.display(),
                                                    config_path.display()
                                                );
                                            } else {
                                                status_msg = format!(
                                                    "Saved preset '{}' ({}) — waiting for daemon to apply...",
                                                    preset, preset_desc
                                                );
                                            }
                                        }
                                    }
                                } else if snap.from_daemon {
                                    if !paths_match(&snap.config_path, config_path) {
                                        status_msg = format!(
                                            "Warning: daemon watches {}, you are editing {}",
                                            snap.config_path.display(),
                                            config_path.display()
                                        );
                                    } else {
                                        status_msg = format!(
                                            "Saved preset '{}' ({}) — waiting for daemon to apply...",
                                            preset, preset_desc
                                        );
                                    }
                                } else {
                                    status_msg = format!(
                                        "Daemon not running — preset '{}' ({}) saved to {}",
                                        preset,
                                        preset_desc,
                                        config_path.display()
                                    );
                                }
                            }
                            Err(ConfigUpdateError::DamagedExistingConfig(e)) => {
                                pending_force_reset = true;
                                status_msg = format!(
                                    "Config file is damaged ({}). Press '4' (Stock/BIOS) to confirm replacing it.",
                                    e
                                );
                            }
                            Err(ConfigUpdateError::Other(e)) => {
                                status_msg = if e.contains("Permission denied")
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
                                        config_permission_hint(config_path)
                                    }
                                } else {
                                    format!("Preset error: {}", e)
                                };
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}
