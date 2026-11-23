use crate::gui::canvas::{
    Framebuffer, COL_AMBER, COL_BG_CARD, COL_BG_CARD_ALT, COL_BORDER, COL_CYAN, COL_EMERALD,
    COL_GOLD, COL_PURPLE, COL_TEXT_MAIN, COL_TEXT_MUTED,
};
use crate::gui::state::{NativeGuiState, UiAction};

use super::GuiSubPanel;

pub struct LimitsAndPresetsPanel;

impl GuiSubPanel for LimitsAndPresetsPanel {
    fn render_panel(
        &self,
        state: &mut NativeGuiState,
        fb: &mut Framebuffer,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        s: f32,
        fs: f32,
    ) {
        state.render_limits_and_presets(fb, x, y, w, h, s, fs);
    }
}

impl NativeGuiState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_limits_and_presets(
        &mut self,
        fb: &mut Framebuffer,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        s: f32,
        fs: f32,
    ) {
        let sc = |v: i32| -> i32 { ((v as f32) * s).round() as i32 };
        let fpx = |base: f32| -> f64 { ((base * fs).max(10.5)) as f64 };
        let min_fpx = (9.5 * s as f64).max(8.5);
        let row_cap = |max_base: f32| -> f64 { (max_base * s).max(10.5) as f64 };
        let bdr = (s.round() as i32).max(1);

        fb.draw_card_thick(x, y, w, h, COL_BG_CARD, COL_BORDER, bdr);
        fb.draw_text_fit(
            x + sc(16),
            y + sc(11),
            w - sc(32),
            "Thermal Limit (TctlMax) & PBO Power Limits (PPT / TDC / EDC)",
            COL_TEXT_MAIN,
            fpx(17.5).min(row_cap(22.0)),
            min_fpx,
            true,
            false,
        );

        let box_w = (w - sc(44)) / 2;
        let box_h = sc(104);
        let val_fpx = fpx(18.5).min(row_cap(21.0));
        let box_hdr_fpx = fpx(14.5).min(row_cap(19.0));
        let box_sub_fpx = fpx(13.0).min(row_cap(17.0));
        let box_btn_fpx = fpx(13.5).min(row_cap(18.0));

        // 1. TctlMax Box
        let b1x = x + sc(16);
        let b1y = y + sc(44);
        fb.draw_card_thick(b1x, b1y, box_w, box_h, COL_BG_CARD_ALT, COL_BORDER, bdr);
        let tctl_max = self.staged_tctl_max.unwrap_or(90);
        let tctl_str = self
            .staged_tctl_max
            .map(|v| format!("{} °C", v))
            .unwrap_or_else(|| "BIOS".to_string());
        let tctl_w = fb.measure_text_px(&tctl_str, val_fpx, true, true);
        fb.draw_text_px(
            b1x + box_w - tctl_w - sc(14),
            b1y + sc(8),
            &tctl_str,
            COL_AMBER,
            val_fpx,
            true,
            true,
        );
        fb.draw_text_fit(
            b1x + sc(14),
            b1y + sc(10),
            box_w - tctl_w - sc(36),
            "TctlMax Thermal Limit (45..95 °C)",
            COL_TEXT_MAIN,
            box_hdr_fpx,
            min_fpx,
            true,
            false,
        );
        self.draw_button_scaled(
            fb,
            b1x + sc(14),
            b1y + sc(40),
            sc(52),
            sc(26),
            if self.staged_tctl_max.is_some() {
                "ON"
            } else {
                "BIOS"
            },
            box_btn_fpx,
            COL_BG_CARD,
            COL_AMBER,
            COL_AMBER,
            s,
            UiAction::ToggleTctlMax,
        );
        self.draw_button_scaled(
            fb,
            b1x + sc(72),
            b1y + sc(40),
            sc(32),
            sc(26),
            "-1",
            box_btn_fpx,
            COL_BG_CARD,
            COL_BORDER,
            COL_TEXT_MAIN,
            s,
            UiAction::StepTctlMax(-1),
        );
        self.draw_slider(
            fb,
            b1x + sc(110),
            b1y + sc(40),
            box_w - sc(164),
            sc(26),
            tctl_max as i32,
            45,
            95,
            COL_AMBER,
            s,
            UiAction::TctlSlider,
        );
        self.draw_button_scaled(
            fb,
            b1x + box_w - sc(48),
            b1y + sc(40),
            sc(34),
            sc(26),
            "+1",
            box_btn_fpx,
            COL_BG_CARD,
            COL_BORDER,
            COL_TEXT_MAIN,
            s,
            UiAction::StepTctlMax(1),
        );
        fb.draw_text_fit(
            b1x + sc(14),
            b1y + sc(74),
            box_w - sc(28),
            "Recommended: 90 °C (Stock: 95 °C, Eco: 85 °C)",
            COL_TEXT_MUTED,
            box_sub_fpx,
            min_fpx,
            false,
            false,
        );

        // 2. PPT Limit Box
        let b2x = b1x + box_w + sc(12);
        fb.draw_card_thick(b2x, b1y, box_w, box_h, COL_BG_CARD_ALT, COL_BORDER, bdr);
        let default_ppt = self
            .snap
            .pm_table
            .as_ref()
            .map(|p| p.ppt_limit_w.round() as u32)
            .filter(|&v| (35..=230).contains(&v))
            .unwrap_or(142);
        let ppt_val = self.staged_ppt.unwrap_or(default_ppt);
        let ppt_str = self
            .staged_ppt
            .map(|v| format!("{} W", v))
            .unwrap_or_else(|| "BIOS".to_string());
        let ppt_w = fb.measure_text_px(&ppt_str, val_fpx, true, true);
        fb.draw_text_px(
            b2x + box_w - ppt_w - sc(14),
            b1y + sc(8),
            &ppt_str,
            COL_CYAN,
            val_fpx,
            true,
            true,
        );
        fb.draw_text_fit(
            b2x + sc(14),
            b1y + sc(10),
            box_w - ppt_w - sc(36),
            "PPT Package Power Limit (35..230 W)",
            COL_TEXT_MAIN,
            box_hdr_fpx,
            min_fpx,
            true,
            false,
        );
        self.draw_button_scaled(
            fb,
            b2x + sc(14),
            b1y + sc(40),
            sc(68),
            sc(26),
            if self.staged_ppt.is_some() {
                "ON"
            } else {
                "BIOS"
            },
            box_btn_fpx,
            COL_BG_CARD,
            COL_CYAN,
            COL_CYAN,
            s,
            UiAction::TogglePpt,
        );
        self.draw_slider(
            fb,
            b2x + sc(90),
            b1y + sc(40),
            box_w - sc(106),
            sc(26),
            ppt_val as i32,
            35,
            230,
            COL_CYAN,
            s,
            UiAction::PptSlider,
        );
        let ppt_hint = match self.snap.pm_table.as_ref().filter(|p| p.ppt_limit_w > 0.0) {
            Some(pm) => format!("Active Limit: {:.0} W  |  65W Eco: 88 W", pm.ppt_limit_w),
            None => "BIOS Default  |  65W Eco: 88 W".to_string(),
        };
        fb.draw_text_fit(
            b2x + sc(14),
            b1y + sc(74),
            box_w - sc(28),
            &ppt_hint,
            COL_TEXT_MUTED,
            box_sub_fpx,
            min_fpx,
            false,
            false,
        );

        // 3. TDC Limit Box
        let b3y = b1y + box_h + sc(12);
        fb.draw_card_thick(b1x, b3y, box_w, box_h, COL_BG_CARD_ALT, COL_BORDER, bdr);
        let default_tdc = self
            .snap
            .pm_table
            .as_ref()
            .map(|p| p.tdc_limit_a.round() as u32)
            .filter(|&v| (20..=180).contains(&v))
            .unwrap_or(110);
        let tdc_val = self.staged_tdc.unwrap_or(default_tdc);
        let tdc_str = self
            .staged_tdc
            .map(|v| format!("{} A", v))
            .unwrap_or_else(|| "BIOS".to_string());
        let tdc_w = fb.measure_text_px(&tdc_str, val_fpx, true, true);
        fb.draw_text_px(
            b1x + box_w - tdc_w - sc(14),
            b3y + sc(8),
            &tdc_str,
            COL_EMERALD,
            val_fpx,
            true,
            true,
        );
        fb.draw_text_fit(
            b1x + sc(14),
            b3y + sc(10),
            box_w - tdc_w - sc(36),
            "TDC Sustained Current Limit (20..180 A)",
            COL_TEXT_MAIN,
            box_hdr_fpx,
            min_fpx,
            true,
            false,
        );
        self.draw_button_scaled(
            fb,
            b1x + sc(14),
            b3y + sc(40),
            sc(68),
            sc(26),
            if self.staged_tdc.is_some() {
                "ON"
            } else {
                "BIOS"
            },
            box_btn_fpx,
            COL_BG_CARD,
            COL_EMERALD,
            COL_EMERALD,
            s,
            UiAction::ToggleTdc,
        );
        self.draw_slider(
            fb,
            b1x + sc(90),
            b3y + sc(40),
            box_w - sc(106),
            sc(26),
            tdc_val as i32,
            20,
            180,
            COL_EMERALD,
            s,
            UiAction::TdcSlider,
        );
        let tdc_hint = match self.snap.pm_table.as_ref().filter(|p| p.tdc_limit_a > 0.0) {
            Some(pm) => format!("Active Limit: {:.0} A  |  65W Eco: 75 A", pm.tdc_limit_a),
            None => "BIOS Default  |  65W Eco: 75 A".to_string(),
        };
        fb.draw_text_fit(
            b1x + sc(14),
            b3y + sc(74),
            box_w - sc(28),
            &tdc_hint,
            COL_TEXT_MUTED,
            box_sub_fpx,
            min_fpx,
            false,
            false,
        );

        // 4. EDC Limit Box
        fb.draw_card_thick(b2x, b3y, box_w, box_h, COL_BG_CARD_ALT, COL_BORDER, bdr);
        let default_edc = self
            .snap
            .pm_table
            .as_ref()
            .map(|p| p.edc_limit_a.round() as u32)
            .filter(|&v| (30..=250).contains(&v))
            .unwrap_or(170);
        let edc_val = self.staged_edc.unwrap_or(default_edc);
        let edc_str = self
            .staged_edc
            .map(|v| format!("{} A", v))
            .unwrap_or_else(|| "BIOS".to_string());
        let edc_w = fb.measure_text_px(&edc_str, val_fpx, true, true);
        fb.draw_text_px(
            b2x + box_w - edc_w - sc(14),
            b3y + sc(8),
            &edc_str,
            COL_PURPLE,
            val_fpx,
            true,
            true,
        );
        fb.draw_text_fit(
            b2x + sc(14),
            b3y + sc(10),
            box_w - edc_w - sc(36),
            "EDC Peak Current Limit (30..250 A)",
            COL_TEXT_MAIN,
            box_hdr_fpx,
            min_fpx,
            true,
            false,
        );
        self.draw_button_scaled(
            fb,
            b2x + sc(14),
            b3y + sc(40),
            sc(68),
            sc(26),
            if self.staged_edc.is_some() {
                "ON"
            } else {
                "BIOS"
            },
            box_btn_fpx,
            COL_BG_CARD,
            COL_PURPLE,
            COL_PURPLE,
            s,
            UiAction::ToggleEdc,
        );
        self.draw_slider(
            fb,
            b2x + sc(90),
            b3y + sc(40),
            box_w - sc(106),
            sc(26),
            edc_val as i32,
            30,
            250,
            COL_PURPLE,
            s,
            UiAction::EdcSlider,
        );
        let edc_hint = match self.snap.pm_table.as_ref().filter(|p| p.edc_limit_a > 0.0) {
            Some(pm) => format!("Active Limit: {:.0} A  |  65W Eco: 150 A", pm.edc_limit_a),
            None => "BIOS Default  |  65W Eco: 150 A".to_string(),
        };
        fb.draw_text_fit(
            b2x + sc(14),
            b3y + sc(74),
            box_w - sc(28),
            &edc_hint,
            COL_TEXT_MUTED,
            box_sub_fpx,
            min_fpx,
            false,
            false,
        );

        let py = b3y + box_h + sc(22);
        fb.draw_text_fit(
            x + sc(16),
            py,
            w - sc(32),
            "One-Click Hardware Profiles (Saves to config.toml; Daemon Applies)",
            COL_TEXT_MAIN,
            fpx(17.5).min(row_cap(22.0)),
            min_fpx,
            true,
            false,
        );

        let presets = [
            (
                "daily",
                "1. Daily Validated (90°C TctlMax / BIOS Power / -10 CO)",
                "Sets 90°C thermal limit + -10 all-core CO and clears PPT/TDC/EDC to BIOS defaults",
                COL_EMERALD,
            ),
            (
                "cppc_tiered",
                "2. CPPC Preferred-Core Tiered (90°C / -10, -12, -15)",
                "Sets 90°C TctlMax + Gold cores at -10, Silver cores at -12, remaining at -15",
                COL_GOLD,
            ),
            (
                "eco_88w",
                "3. 65W-Class Eco Mode (85°C / 88W PPT / 75A TDC / 150A EDC)",
                "Whisper-quiet thermals with -10 all-core CO and ~94% multi-core speed",
                COL_CYAN,
            ),
            (
                "stock",
                "4. BIOS / Firmware Defaults (Stock)",
                "Clears all managed limits, CO, P-State & iGPU settings (firmware defaults return on reboot)",
                COL_TEXT_MUTED,
            ),
        ];

        for (i, (id, title, desc, col)) in presets.iter().enumerate() {
            let col_idx = (i % 2) as i32;
            let row_idx = (i / 2) as i32;
            let px = x + sc(16) + col_idx * (box_w + sc(12));
            let pcard_y = py + sc(30) + row_idx * sc(108);
            fb.draw_card_thick(px, pcard_y, box_w, sc(96), COL_BG_CARD_ALT, *col, bdr);
            fb.draw_text_fit(
                px + sc(14),
                pcard_y + sc(9),
                box_w - sc(28),
                title,
                *col,
                fpx(14.5).min(row_cap(19.0)),
                min_fpx,
                true,
                false,
            );
            fb.draw_text_fit(
                px + sc(14),
                pcard_y + sc(33),
                box_w - sc(28),
                desc,
                COL_TEXT_MUTED,
                fpx(12.5).min(row_cap(16.5)),
                min_fpx,
                false,
                false,
            );
            let btn_lbl = if *id == "stock" && self.pending_force_reset {
                "Confirm Replace Damaged Config"
            } else {
                "Activate Profile"
            };
            let btn_w = if *id == "stock" && self.pending_force_reset {
                sc(250)
            } else {
                sc(170)
            };
            let btn_col = if *id == "stock" && self.pending_force_reset {
                COL_AMBER
            } else {
                *col
            };
            self.draw_button_scaled(
                fb,
                px + sc(14),
                pcard_y + sc(58),
                btn_w,
                sc(28),
                btn_lbl,
                box_btn_fpx,
                COL_BG_CARD,
                btn_col,
                btn_col,
                s,
                UiAction::Preset(id),
            );
        }
    }
}
