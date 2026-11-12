# <img src="assets/cpu-adjust.png" width="36" height="36" align="top" alt="CPUAdjust Icon" /> CPUAdjust (`cpu-adjust`)

**AMD Ryzen 7000 (*Raphael* / Zen 4) SMU Curve Optimizer, PBO Power & Thermal Limit Daemon, CLI, Native X11 Vector GUI, and Interactive TUI.**

[![Build & Test](https://github.com/jjulicher/CPUAdjust/actions/workflows/build.yml/badge.svg)](https://github.com/jjulicher/CPUAdjust/actions/workflows/build.yml)
[![License: GPL v2](https://img.shields.io/badge/License-GPL_v2-blue.svg)](LICENSE)

---

## ⚠️ Hardware & Liability Disclaimer

> **USE AT YOUR OWN RISK.**
>
> `cpu-adjust` writes directly to AMD System Management Unit (SMU) hardware mailboxes (`RSMU` and `MP1`), Precision Boost Overdrive (PBO) Curve Optimizer DLDO PSM voltage registers, package power/current limits (`PPT`, `TDC`, `EDC`, `TDC_SOC`, `EDC_SOC`), PBO FIT reliability scalars, thermal limits (`TctlMax`), `amd_pstate` frequency scaling interfaces, and `amdgpu` Dynamic Power Management (DPM) states.
>
> - **Risk of Instability, Data Loss, or Hardware Damage**: Undervolting, overclocking, raising current/power limits, increasing PBO FIT scalars, or altering thermal limits beyond AMD factory specifications can cause immediate system crashes, silent data corruption, Wheeler Hardware Error Architecture (WHEA) faults, accelerated silicon degradation, or permanent damage to your processor, motherboard, or power delivery components.
> - **Warranty Notice**: Operating an AMD processor outside official specifications or using Precision Boost Overdrive / Curve Optimizer may void hardware warranties offered by AMD or your system/motherboard manufacturer.
> - **No Warranty & Non-Affiliation**: This software is provided **"AS IS"**, without warranty of any kind, express or implied, under the terms of the GNU General Public License v2.0. The authors and contributors shall not be liable for any damages or losses arising from its use. This project is an independent utility and is **not** affiliated with, endorsed by, or sponsored by Advanced Micro Devices, Inc. (AMD).

---

## Screenshots

### 1. System Dashboard — Real-Time Telemetry & Per-Core Curve Optimizer
![CPUAdjust System Dashboard](assets/screenshots/dashboard.jpg)

### 2. Thermal Limits, PBO Power/Current Controls & Hardware Presets
![CPUAdjust Limits and Presets](assets/screenshots/limits-and-presets.jpg)

---

## Overview & Capabilities

`cpu-adjust` interfaces with `/sys/kernel/ryzen_smu_drv/`, `/sys/devices/system/cpu/amd_pstate/`, `/sys/devices/system/cpu/cpufreq/policy*/`, `/sys/class/drm/card*/device/`, and `/sys/class/hwmon/` (`k10temp`, `nct6799`, `amdgpu`, `spd5118`, `nvme`):

1. **Dynamic CPU Topology & Core Count Detection**: Automatically detects physical core count, SMT sibling thread mapping, and CPPC Preferred Core (`highest_perf`) silicon rankings (`detect_num_cores()`). Non-uniform per-core Curve Optimizer offsets verify that all 8 physical cores per active CCD are enabled before writing to `RSMU`/`MP1`, refusing per-core writes with a clear error on 6-core-per-CCD SKUs while still allowing uniform all-core offsets.
2. **Per-Core & All-Core PBO Curve Optimizer**: Real-time read/write access to per-core DLDO PSM voltage margins (`RSMU 0x06` / `MP1 0x35` / readback `RSMU 0xD5`) without rebooting into UEFI/BIOS.
3. **Thermal & Package Power Limits**: Live control over `TctlMax` (`RSMU 0x59` / `MP1 0x3F`), `PPT` (`RSMU 0x56` / `MP1 0x3E`), `TDC_VDD` (`RSMU 0x57` / `MP1 0x3C`), and `EDC_VDD` (`RSMU 0x58` / `MP1 0x3D`). Any limit left unset (`None`) leaves the BIOS firmware value untouched.
4. **Dedicated Hardware Sub-Panels with Active/Inactive Detection & Setup Guides**:
   - **1. System Dashboard**: Rolling telemetry chart (`Tctl`, `Tccd1`, `PPT`, Peak Core Clock) + per-core Curve Optimizer sliders and all-core quick controls.
   - **2. Limits & Presets**: Interactive `TctlMax`, `PPT`, `TDC`, and `EDC` sliders with BIOS-default toggles and one-click presets (`daily`, `cppc_tiered`, `eco_88w`, `stock`).
   - **3. AMD P-State & CPPC**: Energy Performance Preference (`performance`, `balance_performance`, `balance_power`, `power`), CPUFreq governor (`powersave`, `performance`), live min/max frequency caps (`scaling_min_freq`, `scaling_max_freq`), Core Performance Boost (`boost`), and Dynamic EPP (`dynamic_epp`).
   - **4. SMU Advanced & SoC**: Integrated RDNA2 iGPU Curve Optimizer (`RSMU 0x08` / `0xD6`), SoC rail current limits (`TDC_SOC 0x6B`, `EDC_SOC 0x6C`), PBO FIT Scalar (`RSMU 0x5E` / `0x6D`, `1x–10x`), PROCHOT deassertion ramp time (`RSMU 0x5A`), and coupled DDR5 (`FCLK : UCLK : MCLK`) fabric telemetry.
   - **5. Raphael iGPU (DPM)**: `amdgpu` Dynamic Power Management performance level selector (`auto`, `low`, `high`, `profile_standard`, `profile_min_sclk`, `profile_min_mclk`, `profile_peak`), SCLK/FCLK DPM state tables, GPU load, temperature, power, VDDGFX, and VRAM/GTT usage.
   - **Built-in Enablement Instruction Pages**: Every sub-panel automatically detects whether its kernel driver/interface is active via the `HardwareSubsystem` trait. If a subsystem is inactive or not installed (or when clicking `? Setup Guide`), the UI renders a step-by-step enablement and installation guide.

---

## Architecture & Security Model

### Native-GUI-Writes-Config Architecture
`cpu-adjust` separates unprivileged configuration editing from privileged hardware writes:

1. **Unprivileged Writers (Native GUI, TUI, CLI)**:
   - Run as your normal desktop user.
   - Open the existing `/etc/cpu-adjust/config.toml` in-place with `O_RDWR | O_NOFOLLOW | O_NONBLOCK`, verify via `fstat(2)` that it is a regular file, acquire an exclusive `flock(2)` lock across the entire read-modify-validate-serialize-overwrite-truncate-`fsync` cycle, and never create or rename files in `/etc/cpu-adjust`.
   - Never send write or apply commands over HTTP, and never trust the HTTP status endpoint for `config_path` or listener authenticity without verifying that the server side of the connected `ESTABLISHED` socket is owned by `uid 0` in `/proc/net/tcp{,6}`.
2. **Privileged Root Daemon (`cpu-adjust.service`)**:
   - Runs as `root` under `systemd` hardening (`ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes`, `PrivateTmp=yes`, `ReadOnlyPaths=-/etc/cpu-adjust`, `RuntimeDirectory=cpu-adjust`, `RuntimeDirectoryMode=0700`, `MemoryMax=128M`, `TasksMax=64`, `IPAddressDeny=any`, `IPAddressAllow=localhost`) and holds an exclusive liveness lock at `/run/cpu-adjust/daemon.lock` (`0600`).
   - Opens `/etc/cpu-adjust/config.toml` read-only with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, verifies `S_ISREG`, a 64 KiB size cap, and pre/post-read `fstat` consistency (`ino`, `size`, `mtime`, `ctime`), and applies settings best-effort through a verified Raphael SMU handle (`VerifiedSmu`) on a single apply worker thread. The daemon never writes the config file.
   - Exposes a **read-only loopback HTTP status endpoint** (`GET /api/status` and `GET /api/status.kv` on `127.0.0.1:11988`) that serves cached telemetry and the daemon's sanitized config-apply status/errors. Non-loopback bind addresses (`127.0.0.1` / `::1` only), non-loopback peers, untrusted `Host`/`Origin` headers, and non-`GET` methods are rejected.

### `/etc/cpu-adjust` Permissions & Security Model
`scripts/install.sh` creates `/etc/cpu-adjust` owned by `root:root` with mode `0755` (`rwxr-xr-x`) and `/etc/cpu-adjust/config.toml` as a regular file owned by `root:cpu-adjust` with mode `0660` (`rw-rw----`).
- **Why**: Keeping `/etc/cpu-adjust` owned by `root:root 0755` prevents `cpu-adjust` group members from creating, renaming, replacing, or planting symlinks or FIFOs inside `/etc/cpu-adjust`. Mode `0660` prevents non-members from opening or holding `flock` locks on `config.toml`. Group members can only modify the contents of the existing regular file `/etc/cpu-adjust/config.toml` under an `O_NOFOLLOW` + `fstat(S_ISREG)` + `flock(LOCK_EX)` guard.
- **Trade-Off**: Any local process running under a user account that belongs to the `cpu-adjust` group can edit the values inside `/etc/cpu-adjust/config.toml`, which the root daemon will automatically apply to hardware (bounded by `CpuAdjustConfig::validate()` range and topology checks and `VerifiedSmu` hardware family/codename checks). Only add trusted administrative users to the `cpu-adjust` group.

```text
├── src/
│   ├── main.rs                    # CLI entrypoint, subcommand router, and background monitoring daemon
│   ├── config.rs                  # Validated, atomic TOML configuration parser, serializer, and presets
│   ├── smu/                       # Hardware abstraction layer & VerifiedSmu safety wrapper
│   │   ├── mod.rs                 # VerifiedSmu, RyzenSmu mailbox client (RSMU, MP1 & SMN), apply_config
│   │   ├── topology.rs            # CPU core topology, CCD physical-core validation & CPPC rankings
│   │   ├── board_sensors.rs       # Motherboard hwmon sensor scanner (k10temp, NCT6798D, NVMe, DDR5 SPD5118)
│   │   ├── pm_table.rs            # Raphael PM Table (0x00540104) decoder & SmuAdvancedTelemetry
│   │   ├── pstate.rs              # AMD P-State & CPPC sysfs reader/controller (AmdPstateTelemetry)
│   │   └── igpu.rs                # AMD Raphael RDNA2 iGPU DPM sysfs reader/controller (IgpuTelemetry)
│   ├── server/                    # Read-only loopback status server & wire protocol serialization
│   │   ├── mod.rs                 # DaemonSharedState, BackendClient, loopback/Host/Origin guard & GET routes
│   │   └── protocol.rs            # JSON & key-value status wire format serializers/parsers
│   ├── gui/                       # Native X11 + Cairo vector desktop GUI
│   │   ├── mod.rs                 # X11 window lifecycle, background status poller & layout test suite
│   │   ├── canvas.rs              # 2D ARGB framebuffer primitives & Cairo anti-aliased text rendering
│   │   ├── state.rs               # ActiveTab, UiAction, ClickRegion & NativeGuiState state machine
│   │   └── panels/                # GuiSubPanel trait & dedicated sub-panel view renderers
│   │       ├── mod.rs             # GuiSubPanel trait, sidebar/header/KPI chrome, & active tab dispatcher
│   │       ├── dashboard.rs       # System Dashboard (live telemetry chart & per-core Curve Optimizer)
│   │       ├── limits.rs          # Thermal Limit (TctlMax), PBO Power Limits (PPT/TDC/EDC), & Presets
│   │       ├── pstate.rs          # AMD P-State & CPPC (EPP, Governor, Frequency Caps, Boost, Prefcore)
│   │       ├── smu_advanced.rs    # SMU Advanced Controls (iGPU CO, PBO Scalar, SoC TDC/EDC, PROCHOT, DDR5)
│   │       ├── igpu.rs            # Raphael RDNA2 iGPU DPM Performance Levels & VRAM/GTT Telemetry
│   │       └── instructions.rs    # HardwareSubsystem enablement & setup guide page when inactive
│   └── tui.rs                     # Interactive keyboard-driven terminal UI dashboard
├── Cargo.toml                     # Package manifest & release/dev/test optimization profiles (zero external crates)
├── build.rs                       # Native Linux linker discovery (pkg-config / libX11 / libdl) & target checks
├── Makefile                       # Top-level build targets (Rust binary, tests, ryzen_smu module, DKMS, install)
├── .cargo/config.toml             # Cargo build aliases & Zen 4 tuning notes
├── .github/workflows/build.yml    # GitHub Actions CI pipeline (compile check, test suite, release binary & kernel module)
├── driver/ryzen_smu/              # Vendored ryzen_smu v0.1.7 Linux kernel module (install via DKMS)
├── scripts/install.sh             # Release installer (binary, root:root 0755 /etc/cpu-adjust, root:cpu-adjust 0660 config.toml, systemd unit)
├── config.example.toml            # Default no-op configuration template installed to /etc/cpu-adjust/config.toml
├── assets/                        # Application icons & native GUI screenshots
├── systemd/                       # Hardened systemd service unit (cpu-adjust.service) & desktop launcher
└── LICENSE                        # GNU General Public License v2.0 (GPL-2.0-only)
```

---

## Building from Source

`cpu-adjust` is written in **pure Rust (`std` only — zero external Cargo crate dependencies)**, so Cargo builds work completely offline without downloading third-party crates. A single `cpu-adjust` binary contains the root monitoring daemon, native X11 GUI, terminal TUI, and CLI.

### 1. Build Prerequisites

| Component | Requirement | Purpose |
| :--- | :--- | :--- |
| **Rust Toolchain** | `rustc` & `cargo` **≥ 1.70** (2021 edition) | Compiles `cpu-adjust` (`x86_64-unknown-linux-gnu`) |
| **C Toolchain & Make** | `gcc` (or `clang`), `make`, `pkg-config` | Native binary linking & kernel module build |
| **X11 Development Library** | `libX11` headers & link symlink (`libX11.so`) | Linked at build time for `cpu-adjust gui` |
| **Cairo 2D Library** *(optional runtime)* | `libcairo.so.2` | Loaded dynamically via `dlopen(3)` for anti-aliased GUI text (falls back to built-in bitmap font if absent; no `-dev` package needed) |
| **Kernel Headers & DKMS** *(driver)* | `dkms` + headers matching `uname -r` | Builds & auto-rebuilds `driver/ryzen_smu` (`ryzen_smu.ko`) across kernel updates |

Install prerequisites for your Linux distribution:

```bash
# Ubuntu / Debian
sudo apt update
sudo apt install build-essential pkg-config libx11-dev libcairo2 dkms "linux-headers-$(uname -r)" rustc cargo

# Fedora / RHEL
sudo dnf install gcc make pkgconf-pkg-config libX11-devel cairo dkms "kernel-devel-$(uname -r)" rust cargo

# Arch Linux
sudo pacman -S --needed base-devel pkgconf libx11 cairo dkms linux-headers rust

# openSUSE Tumbleweed / Leap
sudo zypper install gcc make pkg-config libX11-devel libcairo2 dkms kernel-default-devel rust cargo
```

> **Tip:** If your distribution packages a Rust toolchain older than `1.70`, install a current stable toolchain via [`rustup`](https://rustup.rs/).

### 2. Building with `make` (Recommended)

The root [`Makefile`](Makefile) wraps both the Cargo build and the vendored `ryzen_smu` kernel module:

```bash
# Clone the repository
git clone https://github.com/jjulicher/CPUAdjust.git
cd CPUAdjust

# Build optimized release binary -> target/release/cpu-adjust
# (opt-level = 3, thin LTO, codegen-units = 1, stripped symbols)
make

# Optional: build with AMD Zen 4 (Ryzen 7000 / Raphael) native instruction tuning (-C target-cpu=znver4)
make ZEN4=1

# Build unoptimized debug binary -> target/debug/cpu-adjust
make debug

# Run warning-strict compiler checks across all targets
make check

# Run the 41-test unit, fake-sysfs/SMU, and multi-resolution GUI layout suite
make test

# Compile standalone driver/ryzen_smu/ryzen_smu.ko against running kernel headers
make driver

# Clean Rust build artifacts (or 'make distclean' to also clean kernel module artifacts)
make clean

# List all available Makefile targets
make help
```

### 3. Building Directly with `cargo`

[`Cargo.toml`](Cargo.toml), [`build.rs`](build.rs), and [`.cargo/config.toml`](.cargo/config.toml) configure native `libX11`/`libdl` linking and Cargo aliases out of the box:

```bash
# Standard release build (uses Cargo.lock and [profile.release])
cargo build --release --locked
# or via the .cargo/config.toml alias:
cargo build-release

# Host-tuned Zen 4 release build
RUSTFLAGS="-C target-cpu=znver4" cargo build --release --locked

# Custom X11 library path (if libX11.so is in a non-standard prefix and pkg-config is unavailable)
X11_LIB_DIR=/opt/X11/lib cargo build --release --locked

# Run all unit, daemon security, fake-SMU, and offscreen Cairo/X11 framebuffer tests
cargo test --all-targets --locked
# or via alias:
cargo test-all
```

### 4. Building & Loading the `ryzen_smu` Kernel Module

`cpu-adjust` requires `/sys/kernel/ryzen_smu_drv/` provided by the vendored `ryzen_smu` v0.1.7 kernel module:

- **Option A — DKMS Installation (Recommended; survives kernel updates):**
  ```bash
  sudo make dkms-install
  sudo modprobe ryzen_smu
  # Optional: auto-load ryzen_smu on boot before cpu-adjust.service starts
  echo "ryzen_smu" | sudo tee /etc/modules-load.d/ryzen_smu.conf
  ```
- **Option B — Standalone `.ko` Build (Current kernel only, without DKMS):**
  ```bash
  make driver
  sudo insmod driver/ryzen_smu/ryzen_smu.ko
  cat /sys/kernel/ryzen_smu_drv/drv_version   # Expect: 0.1.7
  ```

---

## Installation

```bash
# 1. Build and install the ryzen_smu v0.1.7 kernel module via DKMS and load it on boot:
sudo make dkms-install
sudo modprobe ryzen_smu
echo "ryzen_smu" | sudo tee /etc/modules-load.d/ryzen_smu.conf

# 2. Build and install cpu-adjust, /etc/cpu-adjust/config.toml, desktop entry, and cpu-adjust.service:
sudo make install
# (equivalent to: sudo ./scripts/install.sh)

# 3. Add your user to the 'cpu-adjust' group so GUI/TUI/CLI can edit /etc/cpu-adjust/config.toml
#    (log out and back in, or run 'newgrp cpu-adjust', for group membership to take effect):
sudo usermod -aG cpu-adjust "$USER"
newgrp cpu-adjust

# 4. Verify the service status (install.sh automatically enables and restarts cpu-adjust.service):
sudo systemctl status cpu-adjust.service
sudo journalctl -u cpu-adjust.service -f
```

To uninstall the daemon unit, desktop launcher, and `/usr/local/bin/cpu-adjust` (while preserving `/etc/cpu-adjust/config.toml`):

```bash
sudo make uninstall
# Optional: also remove the DKMS kernel module
sudo make dkms-uninstall
```

### Upgrading & Legacy Config Migration
When upgrading from an earlier installation, `sudo ./scripts/install.sh` inspects any previously installed `cpu-adjust.service` unit file for a legacy `--config <path>` argument. If that path is a regular non-symlink file and `/etc/cpu-adjust/config.toml` does not yet exist, `install.sh` migrates it (`root:cpu-adjust 0660`) and prints the migrated settings. Fresh installs copy `config.example.toml` (never the repository's working `config.toml`).

---

## GUI & TUI Usage

```bash
# 1. Launch the Native Rust X11 Desktop GUI (edits /etc/cpu-adjust/config.toml; polls daemon on 127.0.0.1:11988)
#    Automatically detects Xft.dpi and 4K/6K HiDPI screen geometry; use A-/100%/A+ or +/-/0 keys to zoom live.
cpu-adjust gui
# or with an explicit display scale factor (0.75..4.0, e.g. 2.0x):
cpu-adjust gui --scale 2.0

# 2. Launch the Interactive Terminal UI (for terminal / SSH sessions)
cpu-adjust tui
```

---

## CLI Usage

```bash
# View live SMU Curve Optimizer offsets, PM Table power/voltages, CPPC rankings, P-State, and daemon apply status
cpu-adjust status

# Save a hardware preset to /etc/cpu-adjust/config.toml (daemon applies automatically):
#   daily       -> 90°C TctlMax, BIOS PPT/TDC/EDC (unset), -10 all-core CO
#   cppc_tiered -> 90°C TctlMax, BIOS PPT/TDC/EDC (unset), Gold cores -10, Silver cores -12, remaining -15
#   eco_88w     -> 88W PPT / 75A TDC / 150A EDC / 85°C TctlMax, -10 all-core CO
#   stock       -> Clears all managed SMU limits, CO offsets, P-State, and iGPU settings (None / empty;
#                  live sysfs/SMU values persist until reboot; pass --force to replace a damaged config)
cpu-adjust preset cppc_tiered
cpu-adjust preset daily
cpu-adjust preset stock --force

# Set all cores to -10 in config.toml
cpu-adjust set-all -10

# Set a single physical core's CO offset (e.g. Core 1 to -15) in config.toml
cpu-adjust set-core 1 -15

# Set all physical cores individually in config.toml
cpu-adjust set-cores -17,-23,-23,-23,-12,-23,-12,-23

# Set thermal limit (TctlMax) to 90°C in config.toml
cpu-adjust set-temp 90

# Configure AMD P-State Energy Performance Preference (EPP)
cpu-adjust set-epp balance_performance

# Configure Raphael RDNA2 iGPU DPM performance level
cpu-adjust set-igpu-dpm auto

# Configure SMU Advanced parameters (iGPU CO, SoC current limits, PBO FIT scalar)
cpu-adjust set-gfx-co -10
cpu-adjust set-soc-limits 30 45
cpu-adjust set-scalar 1
```

---

## License & Attribution

This project is licensed under the **GNU General Public License v2.0 only (`GPL-2.0-only`)** — see the [`LICENSE`](LICENSE) file for full details.

- **Included Kernel Module (`driver/ryzen_smu/`)**: Based on [`ryzen_smu`](https://github.com/leogx9r/ryzen_smu) / [`amkillam/ryzen_smu`](https://github.com/amkillam/ryzen_smu), Copyright (C) 2020 Leonardo Gates (`leogx9r`) and contributors, licensed under the **GNU General Public License v2.0 (`GPL-2.0-only`)** (see [`driver/ryzen_smu/LICENSE`](driver/ryzen_smu/LICENSE)).
- **Optional Userspace Reference Library (`driver/ryzen_smu/lib/`)**: Copyright (C) 2020 Leonardo Gates (`leogx9r`), licensed under the **GNU Lesser General Public License v3.0 or later (`LGPL-3.0-or-later` / `GPL-3.0-or-later`)** (see [`driver/ryzen_smu/lib/LICENSE`](driver/ryzen_smu/lib/LICENSE)). Note: `cpu-adjust` does not link against `driver/ryzen_smu/lib/`; it communicates directly with `/sys/kernel/ryzen_smu_drv/` from pure Rust.
