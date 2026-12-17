mod config;
mod gui;
mod server;
mod smu;
mod tui;

use std::env;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::Duration;

use config::{ConfigLoadError, CpuAdjustConfig, DEFAULT_CONFIG_PATH};
use server::{
    file_mtime_ms, paths_match, start_daemon_background_services, validate_loopback_bind_addr,
    BackendClient, DEFAULT_HTTP_ADDR,
};
use smu::{
    apply_config, is_effective_root, validate_config_topology, DirectApplyLockOutcome, RyzenSmu,
};

fn print_usage() {
    println!(
        "\
cpu-adjust — AMD Ryzen (AM5) SMU Curve Optimizer, P-State, iGPU & Thermal Control

USAGE:
    cpu-adjust [--config <path>] <COMMAND> [ARGS]

DEFAULT CONFIG:
    {DEFAULT_CONFIG_PATH}

COMMANDS:
    gui [--scale <N>]           Launch Native Rust X11 Desktop GUI (writes config; daemon applies)
    tui                         Launch interactive terminal UI dashboard
    status                      Show SMU firmware, CPPC core rankings, live CO offsets, P-State, and daemon apply status
    apply                       Apply saved configuration from config.toml (root when daemon offline; daemon applies automatically)
    save                        Read current live per-core CO offsets from verified SMU (root only) and save to config.toml
    preset <name> [--force]     Save preset to config.toml (--force replaces a damaged/unparseable config):
                                  daily       : TctlMax 90°C + all-core -10 CO
                                  cppc_tiered : TctlMax 90°C + CPPC-tiered per-core CO (-10/-15/-20)
                                  eco_88w     : 88W PPT / 75A TDC / 150A EDC / 85°C TctlMax + all-core -10 CO
                                  stock       : Clear all managed SMU, CO, P-State & iGPU settings (return to BIOS on reboot)
    set-all <margin>            Set uniform all-core CO margin (-50..10, e.g. -10) in config.toml
    set-core <core_id> <margin> Set sparse CO margin for physical core 0..N-1 (e.g. set-core 1 -20) in config.toml
    set-cores <c0,c1,...>       Set all cores' CO margins (comma-separated) in config.toml
    set-temp <temp_c>           Set TctlMax thermal limit in °C (45..95, e.g. 90) in config.toml
    set-epp <profile>           Set AMD P-State EPP (performance, balance_performance, balance_power, power)
    set-igpu-dpm <level>        Set AMD iGPU DPM level (auto, low, high, profile_standard, profile_peak)
    set-gfx-co <margin>         Set AMD iGPU Curve Optimizer offset (-30..10) in config.toml
    set-soc-limits <tdc> <edc>  Set SoC TDC (10..80 A) and EDC (15..120 A) current limits in config.toml
    set-scalar <1..10>          Set PBO FIT Scalar (1x..10x) in config.toml
    daemon                      Run root daemon: watch config.toml, apply to SMU, and serve read-only loopback status
"
    );
}

fn daemon_addr() -> String {
    env::var("CPU_ADJUST_ADDR").unwrap_or_else(|_| DEFAULT_HTTP_ADDR.to_string())
}

/// Extracts `--config <path>`, `-c <path>`, or `--config=<path>` from any position in `raw_args`,
/// returning `(config_path, remaining_args)`.
fn parse_cli_args(raw_args: &[String]) -> Result<(PathBuf, Vec<String>), String> {
    let mut config_path = PathBuf::from(DEFAULT_CONFIG_PATH);
    let mut filtered = Vec::with_capacity(raw_args.len());
    let mut i = 0;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        if arg == "--config" || arg == "-c" {
            if i + 1 >= raw_args.len() || raw_args[i + 1].is_empty() {
                return Err("Missing configuration file path after --config".to_string());
            }
            config_path = PathBuf::from(&raw_args[i + 1]);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--config=") {
            if val.is_empty() {
                return Err("Missing configuration file path after --config=".to_string());
            }
            config_path = PathBuf::from(val);
            i += 1;
        } else {
            filtered.push(arg.clone());
            i += 1;
        }
    }
    Ok((config_path, filtered))
}

/// Validates and extracts optional `--scale <N>` / `-s <N>` / `--scale=<N>` arguments for the GUI.
fn parse_gui_scale_args(args: &[String]) -> Result<Option<String>, String> {
    let mut scale_opt = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--scale" || arg == "-s" {
            if i + 1 >= args.len() {
                return Err(
                    "Missing scale value after --scale. Usage: cpu-adjust gui [--scale <N>]"
                        .to_string(),
                );
            }
            let val = &args[i + 1];
            let parsed: f64 = val
                .parse()
                .map_err(|_| format!("Invalid GUI scale factor '{}'", val))?;
            if !(0.75..=4.0).contains(&parsed) {
                return Err(format!(
                    "GUI scale factor {} is outside allowed range [0.75, 4.0]",
                    parsed
                ));
            }
            scale_opt = Some(val.clone());
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--scale=") {
            if val.is_empty() {
                return Err(
                    "Missing scale value after --scale=. Usage: cpu-adjust gui [--scale <N>]"
                        .to_string(),
                );
            }
            let parsed: f64 = val
                .parse()
                .map_err(|_| format!("Invalid GUI scale factor '{}'", val))?;
            if !(0.75..=4.0).contains(&parsed) {
                return Err(format!(
                    "GUI scale factor {} is outside allowed range [0.75, 4.0]",
                    parsed
                ));
            }
            scale_opt = Some(val.to_string());
            i += 1;
        } else {
            return Err(format!(
                "Unknown gui option '{}'. Usage: cpu-adjust gui [--scale <N>]",
                arg
            ));
        }
    }
    Ok(scale_opt)
}

fn ensure_exact_args(args: &[String], expected_len: usize, usage: &str) -> Result<(), String> {
    if args.len() < expected_len {
        return Err(format!("Usage: {}", usage));
    }
    if args.len() > expected_len {
        return Err(format!(
            "Unexpected extra argument '{}'. Usage: {}",
            args[expected_len], usage
        ));
    }
    Ok(())
}

/// Post-save notification and root direct-apply helper (Design Decision 3: root direct-apply is
/// gated exclusively by `/run/cpu-adjust/daemon.lock`, never by HTTP probing).
fn finish_config_save(
    smu: &RyzenSmu,
    config_path: &Path,
    saved_cfg: &CpuAdjustConfig,
    description: &str,
) -> Result<(), String> {
    let addr = daemon_addr();
    let client = BackendClient::new(&addr, smu.clone(), config_path);

    if is_effective_root() {
        // Design Decision 3 (#7, #24) & Round 5 Fix 3 (#3): root direct-apply is allowed ONLY when
        // we can acquire `/run/cpu-adjust/daemon.lock`, proving no daemon is running.
        match smu.acquire_direct_apply_lock() {
            DirectApplyLockOutcome::Acquired(_direct_lock) => {
                let res = apply_config(smu, saved_cfg);
                if res.is_ok() {
                    if res.warnings.is_empty() {
                        println!(
                            "[cpu-adjust] Saved {} to {} and applied directly as root (daemon is not running).",
                            description,
                            config_path.display()
                        );
                    } else {
                        println!(
                            "[cpu-adjust] Saved {} to {} and applied directly as root ({}).",
                            description,
                            config_path.display(),
                            res.warnings.join("; ")
                        );
                    }
                    return Ok(());
                } else {
                    return Err(format!(
                        "Saved {} to {}, but hardware apply reported errors: {}",
                        description,
                        config_path.display(),
                        res.summary()
                    ));
                }
            }
            DirectApplyLockOutcome::BusyDirectApply(reason) => {
                println!(
                    "[cpu-adjust] Saved {} to {} ({}; run 'sudo cpu-adjust apply' or start cpu-adjust.service if needed).",
                    description,
                    config_path.display(),
                    reason
                );
                return Ok(());
            }
            DirectApplyLockOutcome::DaemonRunning | DirectApplyLockOutcome::Unprivileged => {}
        }

        // Daemon holds daemon.lock: check if the daemon is watching a different config path.
        if let Some(snap) = client.fetch_daemon_snapshot() {
            if !paths_match(&snap.config_path, config_path) {
                eprintln!(
                    "[cpu-adjust] Warning: daemon watches {}, you are editing {}",
                    snap.config_path.display(),
                    config_path.display()
                );
                println!(
                    "[cpu-adjust] Saved {} to {} (note: running daemon watches {}, so this file was not auto-applied by the daemon).",
                    description,
                    config_path.display(),
                    snap.config_path.display()
                );
                return Ok(());
            }
        }
        println!(
            "[cpu-adjust] Saved {} to {} — running cpu-adjust daemon will apply changes automatically.",
            description,
            config_path.display()
        );
        return Ok(());
    }

    if let Some(snap) = client.fetch_daemon_snapshot() {
        if !paths_match(&snap.config_path, config_path) {
            eprintln!(
                "[cpu-adjust] Warning: daemon watches {}, you are editing {}",
                snap.config_path.display(),
                config_path.display()
            );
            println!(
                "[cpu-adjust] Saved {} to {} (note: running daemon watches {}, so this file was not auto-applied by the daemon).",
                description,
                config_path.display(),
                snap.config_path.display()
            );
            return Ok(());
        }
        println!(
            "[cpu-adjust] Saved {} to {} — cpu-adjust daemon ({}) will apply changes automatically.",
            description,
            config_path.display(),
            addr
        );
        return Ok(());
    }

    if let Some(untrusted_err) = client.untrusted_listener_error() {
        eprintln!("[cpu-adjust] Warning: {}", untrusted_err);
    }

    println!(
        "[cpu-adjust] Saved {} to {} — daemon is not running; changes will apply when cpu-adjust.service starts.",
        description,
        config_path.display()
    );
    Ok(())
}

/// Shared config writer used by CLI `set-*` and `preset` subcommands.
/// Loads -> modifies -> validates -> saves `config_path` under an exclusive `flock`.
fn modify_and_save_config<F>(
    smu: &RyzenSmu,
    config_path: &Path,
    description: &str,
    mutate: F,
) -> Result<(), String>
where
    F: FnOnce(&mut CpuAdjustConfig) -> Result<(), String>,
{
    let cpu_model = smu.cpu_model_name();
    let cpu_dir = smu.cpu_dir.clone();
    let saved_cfg = CpuAdjustConfig::update_file(config_path, |cfg| {
        CpuAdjustConfig::reset_if_foreign_cpu(cfg, &cpu_model, &cpu_dir);
        mutate(cfg)
    })?;
    finish_config_save(smu, config_path, &saved_cfg, description)
}

fn cmd_status(smu: &RyzenSmu, config_path: &Path) -> Result<(), String> {
    let addr = daemon_addr();
    let client = BackendClient::new(&addr, smu.clone(), config_path);
    let snap = client.fetch_snapshot();
    if let Some(untrusted_err) = client.untrusted_listener_error() {
        eprintln!("[cpu-adjust] Warning: {}", untrusted_err);
    }

    let path_mismatch = snap.from_daemon && !paths_match(&snap.config_path, config_path);
    if path_mismatch {
        eprintln!(
            "[cpu-adjust] Warning: daemon watches {}, you are viewing local config {}",
            snap.config_path.display(),
            config_path.display()
        );
    }

    let local_cfg_res = if config_path.exists() {
        Some(CpuAdjustConfig::load_from_path(config_path))
    } else {
        None
    };

    let info = snap.smu_info.as_ref();
    let drv_ver_str = if let Some(i) = info {
        i.drv_version.as_str()
    } else if snap.drv_loaded {
        "loaded"
    } else {
        "not loaded"
    };

    println!("=== AMD Ryzen SMU & CPU Voltage Status ===");
    println!(
        "CPU Model      : {} ({} Physical Cores)",
        snap.cpu_name,
        snap.cores.len()
    );
    println!("Motherboard    : {}", snap.board_name);
    println!("Driver Version : {}", drv_ver_str);
    println!(
        "SMU Firmware   : {}",
        info.map(|i| i.smu_version.as_str()).unwrap_or("-")
    );
    println!(
        "AMD P-State    : {} ({}, EPP: {}, Gov: {}, Boost: {})",
        snap.pstate.scaling_driver,
        snap.pstate.status,
        snap.pstate.epp,
        snap.pstate.scaling_governor,
        if snap.pstate.boost_enabled.unwrap_or(true) {
            "ON"
        } else {
            "OFF"
        }
    );
    if snap.igpu.active {
        println!(
            "AMD iGPU       : {} (DPM: {}, SCLK: {} MHz, Temp: {:.1}°C)",
            snap.igpu.card_name,
            snap.igpu.dpm_level,
            snap.igpu.sclk_mhz.unwrap_or(0),
            snap.igpu.temp_c.unwrap_or(0.0)
        );
    }
    if let Some(temp) = snap
        .board
        .tctl_c
        .or_else(|| snap.pm_table.as_ref().map(|p| p.tctl_value_c))
    {
        println!("Current Tctl   : {:.1} °C", temp);
    }
    if let Some(ref p) = snap.pm_table {
        println!(
            "Package Power  : {:.1} W / {:.0} W PPT (TDC {:.1}/{:.0} A, EDC {:.1}/{:.0} A, Vcore {:.3} V, SoC {:.3} V)",
            p.ppt_value_w, p.ppt_limit_w, p.tdc_value_a, p.tdc_limit_a, p.edc_value_a, p.edc_limit_a, p.vddcr_cpu_v, p.vddcr_soc_v
        );
    }

    if path_mismatch {
        println!(
            "Daemon Config  : {} (TctlMax: {})",
            snap.config_path.display(),
            snap.config
                .tctl_max_c
                .map(|t| format!("{} °C", t))
                .unwrap_or_else(|| "BIOS default".to_string())
        );
        match local_cfg_res {
            Some(Ok(ref c)) => println!(
                "Local Config   : {} (TctlMax: {})",
                config_path.display(),
                c.tctl_max_c
                    .map(|t| format!("{} °C", t))
                    .unwrap_or_else(|| "BIOS default".to_string())
            ),
            Some(Err(ref e)) => println!(
                "Local Config   : {} (invalid: {})",
                config_path.display(),
                e
            ),
            None => println!(
                "Local Config   : {} (not created yet)",
                config_path.display()
            ),
        }
    } else {
        match local_cfg_res {
            Some(Err(ref e)) if !snap.from_daemon => println!(
                "Config File    : {} (invalid: {})",
                config_path.display(),
                e
            ),
            None if !snap.from_daemon => println!(
                "Config File    : {} (not created yet)",
                config_path.display()
            ),
            _ => println!(
                "Config File    : {} (TctlMax: {})",
                snap.config_path.display(),
                snap.config
                    .tctl_max_c
                    .map(|t| format!("{} °C", t))
                    .unwrap_or_else(|| "BIOS default".to_string())
            ),
        }
    }

    let local_mtime_ms = file_mtime_ms(config_path);
    let mtime_for_summary = if snap.from_daemon && !path_mismatch && local_mtime_ms > 0 {
        local_mtime_ms
    } else {
        snap.config_mtime_ms
    };
    let (_, apply_summary) = snap.apply_state_summary(mtime_for_summary);
    println!("Daemon Status  : {}", apply_summary);
    println!();
    println!(
        "{:<8} {:<10} {:<14} {:<12} {:<14} {:<14}",
        "Core", "Threads", "CPPC Ranking", "Cur Freq", "Live SMU CO", "Saved Config CO"
    );
    println!("{}", "-".repeat(76));
    let local_cfg_opt = local_cfg_res.and_then(|r| r.ok());
    for c in &snap.cores {
        let tier_suffix = if c.tier == "Gold #1" || c.tier == "Silver #3" || c.tier == "Silver" {
            format!(" ({})", c.tier)
        } else {
            String::new()
        };
        let live_str = c
            .live_co_opt
            .map(|v| format!("{:+}", v))
            .unwrap_or_else(|| "n/a".to_string());
        let saved_co = if path_mismatch {
            local_cfg_opt
                .as_ref()
                .and_then(|cfg| cfg.effective_core_offset(c.core_id))
        } else {
            c.saved_co_opt
        };
        let saved_str = saved_co
            .map(|v| format!("{:+}", v))
            .unwrap_or_else(|| "-".to_string());
        println!(
            "Core {:<3} {:<10} {:<14} {:<12} {:<14} {:<14}",
            c.core_id,
            c.threads,
            format!("{}{}", c.cppc_ranking, tier_suffix),
            format!("{} MHz", c.cur_freq_mhz),
            live_str,
            saved_str,
        );
    }
    let any_unset_core_differs = snap.cores.iter().any(|c| {
        let saved_co = if path_mismatch {
            local_cfg_opt
                .as_ref()
                .and_then(|cfg| cfg.effective_core_offset(c.core_id))
        } else {
            c.saved_co_opt
        };
        saved_co.is_none() && c.live_co_opt.unwrap_or(0) != 0
    });
    if any_unset_core_differs && !snap.boot_baseline_co_available {
        println!(
            "Note           : Unset CO core(s) have non-zero Live SMU CO and no boot baseline is available (stops managing; current value stays active until reboot)."
        );
    }
    Ok(())
}

/// Exit code used when `cpu-adjust daemon` detects another daemon already holding `/run/cpu-adjust/daemon.lock`.
/// Listed in `RestartPreventExitStatus=75` and `SuccessExitStatus=75` in `systemd/cpu-adjust.service`
/// so systemd does not restart-churn or delete the runtime directory (#1, #12).
pub const EXIT_CODE_ALREADY_RUNNING: i32 = 75;

fn cmd_daemon(smu: &RyzenSmu, config_path: &Path) -> Result<(), String> {
    let listen_addr = daemon_addr();
    validate_loopback_bind_addr(&listen_addr)?;

    // Design Decision 3 (#7, #24) & Round 4 Fix 4 (#1, #12): hold an exclusive flock on
    // `/run/cpu-adjust/daemon.lock` (mode 0600, root) for the daemon's entire lifetime.
    let mut daemon_lock = match smu.acquire_daemon_lock() {
        Ok(guard) => guard,
        Err(e) if e.contains("already running") => {
            eprintln!("[cpu-adjust] {}", e);
            std::process::exit(EXIT_CODE_ALREADY_RUNNING);
        }
        Err(e) => return Err(e),
    };

    println!(
        "[cpu-adjust] Starting CPUAdjust root daemon (config: {}, status API: http://{})...",
        config_path.display(),
        listen_addr
    );

    // Design Decision 1 (#5, #13, #19, #37, #48, #54): driver-not-loaded at startup is an
    // apply/transient condition, NEVER a config parse error.
    if let Err(e) = smu.ensure_driver_loaded() {
        eprintln!("[cpu-adjust] Warning: {}", e);
    }

    let (initial_cfg, initial_mtime, initial_config_error, initial_cpu_reset_notice) =
        match std::fs::symlink_metadata(config_path) {
            Ok(meta) if !meta.file_type().is_file() => {
                let msg = format!(
                    "Refusing to read config {}: not a regular file",
                    config_path.display()
                );
                eprintln!("[cpu-adjust] {}", msg);
                (CpuAdjustConfig::default(), None, Some(msg), None)
            }
            Ok(_) => match CpuAdjustConfig::load_from_path_for_daemon(config_path) {
                Ok((cfg, warnings, fd_mtime)) => {
                    for w in &warnings {
                        eprintln!("Config warning ({}): {}", config_path.display(), w);
                    }
                    let outcome = server::reconcile_config_for_cpu(smu, config_path, cfg);
                    let effective_mtime = outcome.mtime.or(fd_mtime);
                    if let Err(topo_err) = validate_config_topology(&outcome.config, &smu.cpu_dir) {
                        eprintln!(
                            "[cpu-adjust] Topology validation error in {}: {}",
                            config_path.display(),
                            topo_err
                        );
                        (
                            CpuAdjustConfig::default(),
                            effective_mtime,
                            Some(topo_err),
                            None,
                        )
                    } else {
                        (outcome.config, effective_mtime, None, outcome.notice)
                    }
                }
                Err(ConfigLoadError::Transient(msg)) => {
                    // Transient read/empty error at startup: do not consume mtime and do not set config_parse_error
                    // so the background apply worker retries on the next 1s tick (#1, #16, #22).
                    eprintln!(
                        "[cpu-adjust] Transient config read warning at startup: {}",
                        msg
                    );
                    (CpuAdjustConfig::default(), None, None, None)
                }
                Err(ConfigLoadError::InvalidFile(e) | ConfigLoadError::ParseOrValidate(e)) => {
                    let msg = format!("Invalid config {}: {}", config_path.display(), e);
                    eprintln!(
                        "[cpu-adjust] {} — keeping daemon alive without applying invalid values",
                        msg
                    );
                    (
                        CpuAdjustConfig::default(),
                        server::file_mtime(config_path),
                        Some(msg),
                        None,
                    )
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!(
                    "[cpu-adjust] Config file {} not found; starting with no-op default configuration.",
                    config_path.display()
                );
                (CpuAdjustConfig::default(), None, None, None)
            }
            Err(e) => {
                eprintln!(
                    "[cpu-adjust] Transient error inspecting {} at startup: {}",
                    config_path.display(),
                    e.kind()
                );
                (CpuAdjustConfig::default(), None, None, None)
            }
        };

    let service_handle = start_daemon_background_services(
        &listen_addr,
        smu.clone(),
        config_path,
        initial_cfg.clone(),
        initial_mtime,
        initial_config_error,
    )?;

    if let Some(notice) = initial_cpu_reset_notice {
        let mut st = service_handle.lock().unwrap_or_else(|e| e.into_inner());
        if !st.apply_errors.contains(&notice) {
            st.apply_errors.insert(0, notice);
        }
        st.cached_snapshot = None;
    }

    let poll_secs = initial_cfg.poll_interval_secs.clamp(5, 86_400);
    println!(
        "[cpu-adjust] Daemon initialized. Single apply worker watching {} (~1s) and verifying drift every {}s...",
        config_path.display(),
        poll_secs
    );

    // Design Decision 2 (#11, #21, #44, #49, #50): the single background apply worker thread
    // spawned by `start_daemon_background_services` owns all config reloads, applies, retries,
    // and drift correction. The main loop only supervises driver presence and keeps `_daemon_lock`
    // and `service_handle` alive.
    loop {
        let sleep_secs = {
            let st = service_handle.lock().unwrap_or_else(|e| e.into_inner());
            st.config.poll_interval_secs.clamp(5, 86_400)
        };
        thread::sleep(Duration::from_secs(sleep_secs));

        if !daemon_lock.verify_still_linked() {
            match smu.acquire_daemon_lock() {
                Ok(new_guard) => {
                    daemon_lock = new_guard;
                }
                Err(e) => {
                    eprintln!(
                        "[cpu-adjust] Daemon lock {} was replaced and is now held by another process ({}); exiting.",
                        smu.daemon_lock_path.display(),
                        e
                    );
                    std::process::exit(EXIT_CODE_ALREADY_RUNNING);
                }
            }
        }

        if !smu.is_driver_loaded() {
            eprintln!(
                "[cpu-adjust] Warning: ryzen_smu driver unloaded; attempting modprobe ryzen_smu..."
            );
            if let Err(e) = smu.ensure_driver_loaded() {
                eprintln!("[cpu-adjust] Error reloading driver: {}", e);
            }
        }
    }
}

fn parse_preset_args(args: &[String]) -> Result<(String, bool), String> {
    let usage = "Usage: cpu-adjust preset <daily|cppc_tiered|eco_88w|stock> [--force]";
    let mut preset_name: Option<String> = None;
    let mut force = false;
    for arg in &args[1..] {
        if arg == "--force" || arg == "-f" {
            force = true;
        } else if preset_name.is_none() {
            preset_name = Some(arg.clone());
        } else {
            return Err(format!("Unexpected extra argument '{}'. {}", arg, usage));
        }
    }
    let Some(name) = preset_name else {
        return Err(usage.to_string());
    };
    Ok((name, force))
}

fn run() -> Result<(), String> {
    let argv0 = env::args().next().unwrap_or_default();
    let invoked_as_gui = argv0.ends_with("cpu-adjust-gui");

    let raw_args: Vec<String> = env::args().skip(1).collect();
    let (config_path, args) = parse_cli_args(&raw_args)?;

    let smu = RyzenSmu::new();
    let num_cores = smu.num_cores().max(1);

    if args.is_empty() {
        if invoked_as_gui {
            return gui::run_gui(&smu, &config_path);
        }
        print_usage();
        return Ok(());
    }

    let subcmd = args[0].as_str();

    match subcmd {
        "help" | "--help" | "-h" => {
            print_usage();
            Ok(())
        }
        "gui" | "--gui" => {
            if let Some(scale) = parse_gui_scale_args(&args[1..])? {
                env::set_var("CPU_ADJUST_SCALE", scale);
            }
            gui::run_gui(&smu, &config_path)
        }
        arg if invoked_as_gui
            && (arg == "--scale" || arg == "-s" || arg.starts_with("--scale=")) =>
        {
            if let Some(scale) = parse_gui_scale_args(&args)? {
                env::set_var("CPU_ADJUST_SCALE", scale);
            }
            gui::run_gui(&smu, &config_path)
        }
        "tui" | "--tui" => {
            ensure_exact_args(&args, 1, "cpu-adjust tui")?;
            tui::run_tui(&smu, &config_path)
        }
        "preset" => {
            let (preset_name, force) = parse_preset_args(&args)?;
            let mut desc = String::new();
            if force {
                // Design Decision 6 (#17): allow `preset <name> --force` (especially `preset stock --force`)
                // to replace a damaged/unparseable or 0-byte config file under LOCK_EX.
                let cpu_dir = smu.cpu_dir.clone();
                let preset_ref = preset_name.clone();
                let cpu_model = smu.cpu_model_name();
                let cfg = CpuAdjustConfig::overwrite_file_forced(&config_path, |c| {
                    c.cpu_model = Some(cpu_model);
                    desc = c
                        .apply_preset_from_sysfs(&preset_ref, &cpu_dir)?
                        .to_string();
                    validate_config_topology(c, &cpu_dir)?;
                    Ok(())
                })?;
                finish_config_save(
                    &smu,
                    &config_path,
                    &cfg,
                    &format!("preset '{}' (--force)", preset_name),
                )?;
            } else {
                modify_and_save_config(
                    &smu,
                    &config_path,
                    &format!("preset '{}'", preset_name),
                    |cfg| {
                        desc = cfg
                            .apply_preset_from_sysfs(&preset_name, &smu.cpu_dir)?
                            .to_string();
                        validate_config_topology(cfg, &smu.cpu_dir)?;
                        Ok(())
                    },
                )?;
            }
            if (preset_name == "stock" || preset_name == "default")
                && smu::BootBaseline::load_existing(&smu).is_none()
            {
                println!(
                    "[cpu-adjust] Preset '{}': stops managing; current value stays active until reboot",
                    preset_name
                );
            } else {
                println!("[cpu-adjust] Preset '{}': {}", preset_name, desc);
            }
            Ok(())
        }
        "status" => {
            ensure_exact_args(&args, 1, "cpu-adjust status")?;
            cmd_status(&smu, &config_path)
        }
        "apply" => {
            ensure_exact_args(&args, 1, "cpu-adjust apply")?;
            let addr = daemon_addr();
            let client = BackendClient::new(&addr, smu.clone(), &config_path);
            if !is_effective_root() {
                // Design Decision 5 (#8, #41, #62): call `fetch_daemon_snapshot()` first so post-connect
                // UID verification runs, then check `untrusted_listener_error()` and exit non-zero on a squatted port.
                let snap_opt = client.fetch_daemon_snapshot();
                if let Some(untrusted_err) = client.untrusted_listener_error() {
                    return Err(format!("Refusing to trust daemon: {}", untrusted_err));
                }
                if let Some(snap) = snap_opt {
                    if !paths_match(&snap.config_path, &config_path) {
                        return Err(format!(
                            "Warning: daemon watches {}, you are editing {}",
                            snap.config_path.display(),
                            config_path.display()
                        ));
                    }
                    let local_mtime = file_mtime_ms(&config_path);
                    let (code, summary) = snap.apply_state_summary(local_mtime);
                    println!(
                        "[cpu-adjust] Note: cpu-adjust.service watches {} and applies changes automatically ({}).",
                        config_path.display(),
                        summary
                    );
                    if code == "error" {
                        return Err(summary);
                    }
                } else {
                    println!(
                        "[cpu-adjust] Note: cpu-adjust.service applies {} automatically when running. Start the service or run 'sudo cpu-adjust apply' to apply directly as root.",
                        config_path.display()
                    );
                }
                return Ok(());
            }
            if !config_path.exists() {
                return Err(format!(
                    "Configuration file {} does not exist",
                    config_path.display()
                ));
            }
            let raw_cfg = CpuAdjustConfig::load_from_path(&config_path)?;

            // Design Decision 3 (#7, #24, #39) & Round 5 Fix 3 (#3): only direct-apply as root if no daemon holds daemon.lock.
            let _direct_lock = match smu.acquire_direct_apply_lock() {
                DirectApplyLockOutcome::Acquired(guard) => guard,
                DirectApplyLockOutcome::BusyDirectApply(reason) => {
                    return Err(format!("{}; retry in a moment.", reason));
                }
                DirectApplyLockOutcome::DaemonRunning | DirectApplyLockOutcome::Unprivileged => {
                    if let Some(snap) = client.fetch_daemon_snapshot() {
                        if !paths_match(&snap.config_path, &config_path) {
                            return Err(format!(
                                "Refusing direct hardware apply while cpu-adjust.service is running and watching {} (you specified {}). Update {} or stop cpu-adjust.service first.",
                                snap.config_path.display(),
                                config_path.display(),
                                snap.config_path.display()
                            ));
                        }
                        let local_mtime = file_mtime_ms(&config_path);
                        let (code, summary) = snap.apply_state_summary(local_mtime);
                        println!(
                            "[cpu-adjust] cpu-adjust.service is running and manages {} ({}).",
                            config_path.display(),
                            summary
                        );
                        if code == "error" {
                            return Err(summary);
                        }
                        return Ok(());
                    }
                    println!(
                        "[cpu-adjust] cpu-adjust.service holds the daemon lock and applies {} automatically.",
                        config_path.display()
                    );
                    return Ok(());
                }
            };

            let outcome = server::reconcile_config_for_cpu(&smu, &config_path, raw_cfg);
            if outcome.was_reset {
                if let Some(ref notice) = outcome.notice {
                    println!("[cpu-adjust] {}", notice);
                }
            }
            let cfg = outcome.config;
            validate_config_topology(&cfg, &smu.cpu_dir)?;

            let res = apply_config(&smu, &cfg);
            if res.is_ok() {
                if res.warnings.is_empty() {
                    println!(
                        "[cpu-adjust] Applied configuration from {} directly to hardware.",
                        config_path.display()
                    );
                } else {
                    println!(
                        "[cpu-adjust] Applied configuration from {} directly to hardware ({}).",
                        config_path.display(),
                        res.warnings.join("; ")
                    );
                }
                Ok(())
            } else {
                Err(format!("Apply completed with errors: {}", res.summary()))
            }
        }
        "save" => {
            ensure_exact_args(&args, 1, "cpu-adjust save")?;
            if !is_effective_root() {
                return Err(
                    "Refusing to save live SMU values: 'cpu-adjust save' requires root privileges and a verified SMU"
                        .to_string(),
                );
            }
            smu.ensure_driver_loaded()?;
            let verified = smu.verify()?;
            let live_offsets = verified.get_all_core_co_margins()?;
            // Design Decision 3 (#42): root `save` writes live CO margins to config.toml and NEVER
            // re-applies other config fields to hardware as a side effect.
            let cpu_model = smu.cpu_model_name();
            let cpu_dir = smu.cpu_dir.clone();
            CpuAdjustConfig::update_file(&config_path, |cfg| {
                CpuAdjustConfig::reset_if_foreign_cpu(cfg, &cpu_model, &cpu_dir);
                cfg.all_core_offset = None;
                cfg.sparse_core_offsets.clear();
                cfg.core_offsets = live_offsets.clone();
                validate_config_topology(cfg, &smu.cpu_dir)?;
                Ok(())
            })?;
            println!(
                "[cpu-adjust] Saved live SMU Curve Optimizer offsets {:?} to {}.",
                live_offsets,
                config_path.display()
            );
            Ok(())
        }
        "set-all" => {
            ensure_exact_args(
                &args,
                2,
                "cpu-adjust set-all <margin> (e.g. cpu-adjust set-all -10)",
            )?;
            let val_str = &args[1];
            let margin: i16 = val_str
                .parse()
                .map_err(|e| format!("Invalid margin '{}': {}", val_str, e))?;
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("all-core CO offset {:+}", margin),
                |cfg| {
                    cfg.all_core_offset = Some(margin);
                    cfg.core_offsets.clear();
                    cfg.sparse_core_offsets.clear();
                    validate_config_topology(cfg, &smu.cpu_dir)?;
                    Ok(())
                },
            )
        }
        "set-core" => {
            ensure_exact_args(
                &args,
                3,
                &format!(
                    "cpu-adjust set-core <core_id 0..{}> <margin> (e.g. cpu-adjust set-core 1 -20)",
                    num_cores - 1
                ),
            )?;
            let core_id: usize = args[1]
                .parse()
                .map_err(|e| format!("Invalid core_id '{}': {}", args[1], e))?;
            if core_id >= num_cores {
                return Err(format!("core_id must be 0..{}", num_cores - 1));
            }
            let margin: i16 = args[2]
                .parse()
                .map_err(|e| format!("Invalid margin '{}': {}", args[2], e))?;
            // Design Decision 9 (#14, #43): `set-core` writes ONLY the specified core's offset
            // (using `[curve_optimizer] core_N` when dense `core_offsets` does not cover `core_id`),
            // never reading live hardware CO into `core_offsets` and never padding with 0.
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("Core {} CO offset {:+}", core_id, margin),
                |cfg| {
                    if core_id < cfg.core_offsets.len() {
                        cfg.core_offsets[core_id] = margin;
                        cfg.sparse_core_offsets.remove(&core_id);
                    } else {
                        cfg.sparse_core_offsets.insert(core_id, margin);
                    }
                    validate_config_topology(cfg, &smu.cpu_dir)?;
                    Ok(())
                },
            )
        }
        "set-cores" => {
            ensure_exact_args(
                &args,
                2,
                "cpu-adjust set-cores <c0,c1,...> (e.g. -10,-20,-15,-20,-10,-18,-10,-15)",
            )?;
            let list_str = &args[1];
            let parts: Vec<&str> = list_str.split(',').map(|s| s.trim()).collect();
            if parts.len() != num_cores {
                return Err(format!(
                    "Expected {} comma-separated core offsets, got {}",
                    num_cores,
                    parts.len()
                ));
            }
            let mut new_offsets = vec![0i16; num_cores];
            for (i, part) in parts.iter().enumerate().take(num_cores) {
                new_offsets[i] = part
                    .parse()
                    .map_err(|e| format!("Invalid offset '{}' for core {}: {}", part, i, e))?;
            }
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("per-core CO offsets {:?}", new_offsets),
                |cfg| {
                    cfg.all_core_offset = None;
                    cfg.sparse_core_offsets.clear();
                    cfg.core_offsets = new_offsets;
                    validate_config_topology(cfg, &smu.cpu_dir)?;
                    Ok(())
                },
            )
        }
        "set-temp" => {
            ensure_exact_args(
                &args,
                2,
                "cpu-adjust set-temp <temp_c> (e.g. cpu-adjust set-temp 90)",
            )?;
            let temp_str = &args[1];
            let temp_c: u32 = temp_str
                .parse()
                .map_err(|e| format!("Invalid temperature '{}': {}", temp_str, e))?;
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("TctlMax thermal limit {}°C", temp_c),
                |cfg| {
                    cfg.tctl_max_c = Some(temp_c);
                    Ok(())
                },
            )
        }
        "set-epp" => {
            ensure_exact_args(
                &args,
                2,
                "cpu-adjust set-epp <performance|balance_performance|balance_power|power>",
            )?;
            let epp = &args[1];
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("AMD P-State EPP '{}'", epp),
                |cfg| {
                    cfg.pstate_epp = Some(epp.clone());
                    Ok(())
                },
            )
        }
        "set-igpu-dpm" => {
            ensure_exact_args(
                &args,
                2,
                "cpu-adjust set-igpu-dpm <auto|low|high|profile_standard|profile_min_sclk|profile_min_mclk|profile_peak>",
            )?;
            let level = &args[1];
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("AMD iGPU DPM level '{}'", level),
                |cfg| {
                    cfg.igpu_dpm_level = Some(level.clone());
                    Ok(())
                },
            )
        }
        "set-gfx-co" => {
            ensure_exact_args(&args, 2, "cpu-adjust set-gfx-co <margin -30..10>")?;
            let val_str = &args[1];
            let margin: i16 = val_str
                .parse()
                .map_err(|e| format!("Invalid iGPU CO margin '{}': {}", val_str, e))?;
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("AMD iGPU CO {:+}", margin),
                |cfg| {
                    cfg.gfx_co_margin = Some(margin);
                    Ok(())
                },
            )
        }
        "set-soc-limits" => {
            ensure_exact_args(
                &args,
                3,
                "cpu-adjust set-soc-limits <tdc_soc_a> <edc_soc_a>",
            )?;
            let tdc: u32 = args[1]
                .parse()
                .map_err(|e| format!("Invalid TDC_SOC '{}': {}", args[1], e))?;
            let edc: u32 = args[2]
                .parse()
                .map_err(|e| format!("Invalid EDC_SOC '{}': {}", args[2], e))?;
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("SoC current limits TDC_SOC={}A, EDC_SOC={}A", tdc, edc),
                |cfg| {
                    cfg.tdc_soc_limit_a = Some(tdc);
                    cfg.edc_soc_limit_a = Some(edc);
                    Ok(())
                },
            )
        }
        "set-scalar" => {
            ensure_exact_args(&args, 2, "cpu-adjust set-scalar <1..10>")?;
            let val_str = &args[1];
            let scalar: u32 = val_str
                .parse()
                .map_err(|e| format!("Invalid PBO FIT scalar '{}': {}", val_str, e))?;
            modify_and_save_config(
                &smu,
                &config_path,
                &format!("PBO FIT Scalar {}x", scalar),
                |cfg| {
                    cfg.pbo_scalar = Some(scalar);
                    Ok(())
                },
            )
        }
        "daemon" => {
            ensure_exact_args(&args, 1, "cpu-adjust daemon")?;
            cmd_daemon(&smu, &config_path)
        }
        other => Err(format!(
            "Unknown command '{}'. Run 'cpu-adjust --help' for usage.",
            other
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_args_config_in_any_position() {
        let raw = vec![
            "set-temp".to_string(),
            "85".to_string(),
            "--config".to_string(),
            "/tmp/custom.toml".to_string(),
        ];
        let (path, rest) = parse_cli_args(&raw).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/custom.toml"));
        assert_eq!(rest, vec!["set-temp".to_string(), "85".to_string()]);

        let raw_eq = vec![
            "preset".to_string(),
            "--config=/tmp/other.toml".to_string(),
            "daily".to_string(),
        ];
        let (path2, rest2) = parse_cli_args(&raw_eq).unwrap();
        assert_eq!(path2, PathBuf::from("/tmp/other.toml"));
        assert_eq!(rest2, vec!["preset".to_string(), "daily".to_string()]);

        assert!(parse_cli_args(&["--config".to_string()]).is_err());
        assert!(parse_cli_args(&["--config=".to_string()]).is_err());
    }

    #[test]
    fn test_parse_gui_scale_args_and_reject_trailing() {
        assert_eq!(
            parse_gui_scale_args(&["--scale".to_string(), "1.5".to_string()]).unwrap(),
            Some("1.5".to_string())
        );
        assert_eq!(
            parse_gui_scale_args(&["-s".to_string(), "2.0".to_string()]).unwrap(),
            Some("2.0".to_string())
        );
        assert_eq!(
            parse_gui_scale_args(&["--scale=1.25".to_string()]).unwrap(),
            Some("1.25".to_string())
        );
        assert!(parse_gui_scale_args(&["--scale".to_string(), "0.6".to_string()]).is_err());
        assert!(parse_gui_scale_args(&["--scale=0.6".to_string()]).is_err());
        assert!(parse_gui_scale_args(&["--scale".to_string()]).is_err());
        assert!(parse_gui_scale_args(&["--unknown".to_string()]).is_err());

        assert_eq!(
            parse_preset_args(&["preset".to_string(), "stock".to_string()]).unwrap(),
            ("stock".to_string(), false)
        );
        assert_eq!(
            parse_preset_args(&[
                "preset".to_string(),
                "stock".to_string(),
                "--force".to_string()
            ])
            .unwrap(),
            ("stock".to_string(), true)
        );
        assert!(parse_preset_args(&[
            "preset".to_string(),
            "stock".to_string(),
            "extra".to_string()
        ])
        .is_err());

        assert!(ensure_exact_args(
            &[
                "set-temp".to_string(),
                "85".to_string(),
                "extra".to_string()
            ],
            2,
            "cpu-adjust set-temp <temp_c>"
        )
        .is_err());
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("Error: {}", err);
        process::exit(1);
    }
}
