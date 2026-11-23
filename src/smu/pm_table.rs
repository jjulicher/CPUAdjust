use super::{HardwareSubsystem, MAX_RYZEN_CORES};

/// Decoded live SMU PM Table (`0x00540104`) telemetry for Raphael (Ryzen 7000)
#[derive(Debug, Clone)]
pub struct PmTableTelemetry {
    pub pm_version: u32,
    pub ppt_limit_w: f32,
    pub ppt_value_w: f32,
    pub tdc_limit_a: f32,
    pub tdc_value_a: f32,
    pub edc_limit_a: f32,
    pub edc_value_a: f32,
    pub tctl_limit_c: f32,
    pub tctl_value_c: f32,
    pub vddcr_cpu_v: f32,
    pub vddcr_soc_v: f32,
    pub socket_power_w: f32,
    pub fclk_mhz: f32,
    pub uclk_mhz: f32,
    pub mclk_mhz: f32,
    pub core_power_w: [f32; MAX_RYZEN_CORES],
    pub core_voltage_v: [f32; MAX_RYZEN_CORES],
    pub core_temp_c: [f32; MAX_RYZEN_CORES],
    pub core_clk_ghz: [f32; MAX_RYZEN_CORES],
    pub core_eff_clk_ghz: [f32; MAX_RYZEN_CORES],
    pub core_c0_pct: [f32; MAX_RYZEN_CORES],
}

/// Advanced SMU, SoC Rail, & DDR5 Memory Fabric telemetry & state (`/sys/kernel/ryzen_smu_drv/`)
#[derive(Debug, Clone)]
pub struct SmuAdvancedTelemetry {
    pub active: bool,
    pub gfx_co_margin: Option<i16>,
    pub pbo_scalar: Option<u32>,
    pub tdc_soc_limit_a: Option<u32>,
    pub edc_soc_limit_a: Option<u32>,
    pub prochot_ramp_ms: Option<u32>,
    pub fclk_mhz: Option<f32>,
    pub uclk_mhz: Option<f32>,
    pub mclk_mhz: Option<f32>,
    pub vddcr_soc_v: Option<f32>,
    pub coupled_mode: bool,
}

impl Default for SmuAdvancedTelemetry {
    fn default() -> Self {
        Self {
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
        }
    }
}

const SMU_ADV_SETUP_STEPS: &[(&str, &str)] = &[
    (
        "1. Install & Load the ryzen_smu Kernel Module via DKMS",
        "sudo cp -r driver/ryzen_smu /usr/src/ryzen_smu-0.1.7\nsudo dkms add -m ryzen_smu -v 0.1.7 && sudo dkms build -m ryzen_smu -v 0.1.7 && sudo dkms install -m ryzen_smu -v 0.1.7\nsudo modprobe ryzen_smu\necho \"ryzen_smu\" | sudo tee /etc/modules-load.d/ryzen_smu.conf",
    ),
    (
        "2. Verify Driver Interface & CPU Codename (Raphael 20 / Granite Ridge 23)",
        "ls -la /sys/kernel/ryzen_smu_drv/\ncat /sys/kernel/ryzen_smu_drv/drv_version    # Expected: 0.1.7\ncat /sys/kernel/ryzen_smu_drv/codename       # Expected: 20 (Raphael) or 23 (Granite Ridge)",
    ),
    (
        "3. Install CPUAdjust Service & Config Permissions",
        "sudo ./scripts/install.sh\nsudo usermod -aG cpu-adjust $USER   # Re-login so the native GUI can save /etc/cpu-adjust/config.toml",
    ),
    (
        "4. Ensure UEFI / BIOS Prerequisites",
        "In BIOS Setup -> Advanced -> AMD Overclocking -> Precision Boost Overdrive: set PBO to 'Advanced' so RSMU mailbox commands (0x06..0x08, 0x5A, 0x5E, 0x6B, 0x6C) are unlocked.",
    ),
];

impl HardwareSubsystem for SmuAdvancedTelemetry {
    fn subsystem_name(&self) -> &'static str {
        "AMD SMU Advanced & SoC Controls"
    }

    fn driver_or_module_name(&self) -> &'static str {
        "ryzen_smu (v0.1.7)"
    }

    fn sysfs_interface_path(&self) -> &'static str {
        "/sys/kernel/ryzen_smu_drv/"
    }

    fn is_active(&self) -> bool {
        self.active
    }

    fn setup_guide_steps(&self) -> &'static [(&'static str, &'static str)] {
        SMU_ADV_SETUP_STEPS
    }
}

pub const PM_TABLE_VERSION_RAPHAEL: u32 = 0x0054_0104;
pub const PM_TABLE_VERSION_GRANITE_RIDGE_1CCD: u32 = 0x0062_0105;
pub const PM_TABLE_VERSION_GRANITE_RIDGE_2CCD: u32 = 0x0062_0205;

struct PmTableLayout {
    min_floats: usize,
    edc_limit_idx: usize,
    edc_value_idx: usize,
    fclk_idx: usize,
    uclk_idx: usize,
    mclk_idx: usize,
    core_base: usize,
    core_slots: usize,
}

fn pm_table_layout(pm_version: u32) -> Result<PmTableLayout, String> {
    match pm_version {
        0x0054_0100..=0x0054_0108 => Ok(PmTableLayout {
            min_floats: 349,
            edc_limit_idx: 61,
            edc_value_idx: 62,
            fclk_idx: 70,
            uclk_idx: 74,
            mclk_idx: 78,
            core_base: 293,
            core_slots: 8,
        }),
        0x0054_0004 | 0x0054_0005 | 0x0054_0208 => Ok(PmTableLayout {
            min_floats: 390,
            edc_limit_idx: 61,
            edc_value_idx: 62,
            fclk_idx: 70,
            uclk_idx: 74,
            mclk_idx: 78,
            core_base: 293,
            core_slots: 16,
        }),
        PM_TABLE_VERSION_GRANITE_RIDGE_1CCD => Ok(PmTableLayout {
            min_floats: 349,
            edc_limit_idx: 63,
            edc_value_idx: 64,
            fclk_idx: 71,
            uclk_idx: 75,
            mclk_idx: 79,
            core_base: 301,
            core_slots: 8,
        }),
        PM_TABLE_VERSION_GRANITE_RIDGE_2CCD => Ok(PmTableLayout {
            min_floats: 397,
            edc_limit_idx: 63,
            edc_value_idx: 64,
            fclk_idx: 71,
            uclk_idx: 75,
            mclk_idx: 79,
            core_base: 301,
            core_slots: 16,
        }),
        _ => Err(format!("Unsupported PM table version 0x{:08X}", pm_version)),
    }
}

/// Parses raw little-endian float bytes from a supported Raphael or Granite Ridge PM Table.
pub fn parse_pm_table_bytes(pm_version: u32, raw_bytes: &[u8]) -> Result<PmTableTelemetry, String> {
    let layout = pm_table_layout(pm_version)?;
    let float_count = raw_bytes.len() / 4;
    if float_count < layout.min_floats {
        return Err(format!(
            "PM table too small for version 0x{:08X}: got {} floats ({} bytes), expected at least {}",
            pm_version,
            float_count,
            raw_bytes.len(),
            layout.min_floats
        ));
    }

    let read_f32 = |idx: usize| -> f32 {
        let off = idx * 4;
        if off + 4 > raw_bytes.len() {
            return 0.0;
        }
        let val = f32::from_le_bytes([
            raw_bytes[off],
            raw_bytes[off + 1],
            raw_bytes[off + 2],
            raw_bytes[off + 3],
        ]);
        if val.is_finite() {
            val
        } else {
            0.0
        }
    };

    let mut raw_power = [0.0f32; MAX_RYZEN_CORES];
    let mut raw_voltage = [0.0f32; MAX_RYZEN_CORES];
    let mut raw_temp = [0.0f32; MAX_RYZEN_CORES];
    let mut raw_clk = [0.0f32; MAX_RYZEN_CORES];
    let mut raw_eff_clk = [0.0f32; MAX_RYZEN_CORES];
    let mut raw_c0 = [0.0f32; MAX_RYZEN_CORES];

    let stride = layout.core_slots;
    let slots = stride.min(MAX_RYZEN_CORES);
    for s in 0..slots {
        raw_power[s] = read_f32(layout.core_base + s);
        raw_voltage[s] = read_f32(layout.core_base + stride + s);
        raw_temp[s] = read_f32(layout.core_base + 2 * stride + s);
        raw_clk[s] = read_f32(layout.core_base + 3 * stride + s);
        raw_eff_clk[s] = read_f32(layout.core_base + 4 * stride + s);
        raw_c0[s] = read_f32(layout.core_base + 5 * stride + s);
    }

    // Compact fused-off core slots (e.g. 12-core 7900X/9900X in a 16-slot 2-CCD PM table)
    // sequentially into 0..active.len() so they align with logical physical core indices.
    let active: Vec<usize> = (0..slots)
        .filter(|&s| raw_voltage[s] > 0.0 || raw_clk[s] > 0.0 || raw_power[s] > 0.0)
        .collect();

    let mut core_power_w = [0.0f32; MAX_RYZEN_CORES];
    let mut core_voltage_v = [0.0f32; MAX_RYZEN_CORES];
    let mut core_temp_c = [0.0f32; MAX_RYZEN_CORES];
    let mut core_clk_ghz = [0.0f32; MAX_RYZEN_CORES];
    let mut core_eff_clk_ghz = [0.0f32; MAX_RYZEN_CORES];
    let mut core_c0_pct = [0.0f32; MAX_RYZEN_CORES];

    if !active.is_empty() && active.len() < slots {
        for (dst, &src) in active.iter().enumerate() {
            core_power_w[dst] = raw_power[src];
            core_voltage_v[dst] = raw_voltage[src];
            core_temp_c[dst] = raw_temp[src];
            core_clk_ghz[dst] = raw_clk[src];
            core_eff_clk_ghz[dst] = raw_eff_clk[src];
            core_c0_pct[dst] = raw_c0[src];
        }
    } else {
        core_power_w[..slots].copy_from_slice(&raw_power[..slots]);
        core_voltage_v[..slots].copy_from_slice(&raw_voltage[..slots]);
        core_temp_c[..slots].copy_from_slice(&raw_temp[..slots]);
        core_clk_ghz[..slots].copy_from_slice(&raw_clk[..slots]);
        core_eff_clk_ghz[..slots].copy_from_slice(&raw_eff_clk[..slots]);
        core_c0_pct[..slots].copy_from_slice(&raw_c0[..slots]);
    }

    Ok(PmTableTelemetry {
        pm_version,
        ppt_limit_w: read_f32(2),
        ppt_value_w: read_f32(3),
        tdc_limit_a: read_f32(8),
        tdc_value_a: read_f32(9),
        tctl_limit_c: read_f32(10),
        tctl_value_c: read_f32(11),
        edc_limit_a: read_f32(layout.edc_limit_idx),
        edc_value_a: read_f32(layout.edc_value_idx),
        vddcr_cpu_v: read_f32(18),
        vddcr_soc_v: read_f32(19),
        socket_power_w: read_f32(26),
        fclk_mhz: read_f32(layout.fclk_idx),
        uclk_mhz: read_f32(layout.uclk_idx),
        mclk_mhz: read_f32(layout.mclk_idx),
        core_power_w,
        core_voltage_v,
        core_temp_c,
        core_clk_ghz,
        core_eff_clk_ghz,
        core_c0_pct,
    })
}
