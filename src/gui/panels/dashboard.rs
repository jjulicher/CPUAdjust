use crate::gui::canvas::{
    Framebuffer, COL_AMBER, COL_BG_CARD, COL_BG_CARD_ALT, COL_BG_INPUT, COL_BORDER, COL_CYAN,
    COL_EMERALD, COL_GOLD, COL_PURPLE, COL_ROSE, COL_SILVER, COL_TEXT_MAIN, COL_TEXT_MUTED,
};
use crate::gui::state::{NativeGuiState, UiAction};

use super::GuiSubPanel;

pub struct DashboardPanel;

impl GuiSubPanel for DashboardPanel {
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
        let sc = |v: i32| -> i32 { ((v as f32) * s).round() as i32 };
        let min_ch = sc(155);
        let max_ch = sc(260).max(min_ch);
        let chart_h = ((h * 30) / 100).max(min_ch).min(max_ch);
        let cores_h = (h - chart_h - sc(12)).max(sc(180));
        state.render_telemetry_chart(fb, x, y, w, chart_h, s, fs);
        state.render_cores_panel(fb, x, y + chart_h + sc(12), w, cores_h, s, fs);
    }
}

impl NativeGuiState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_telemetry_chart(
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
        let bdr = (s.round() as i32).max(1);

        fb.draw_card_thick(x, y, w, h, COL_BG_CARD, COL_BORDER, bdr);

        let leg_fpx = fpx(12.0).min((14.0 * s as f64).max(10.5));
        let sw_sz = sc(9).max(6);
        let legend_items = [
            ("Tctl (°C)", COL_AMBER),
            ("Tccd1 (°C)", COL_ROSE),
            ("PPT (W)", COL_CYAN),
            ("Boost (GHzx10)", COL_EMERALD),
        ];
        let mut cur_lx = x + w - sc(16);
        for &(lbl, col) in legend_items.iter().rev() {
            let lw = fb.measure_text_px(lbl, leg_fpx, true, false);
            cur_lx -= lw;
            fb.draw_text_px(cur_lx, y + sc(9), lbl, col, leg_fpx, true, false);
            cur_lx -= sw_sz + sc(5);
            let sw_y = y + sc(9) + ((leg_fpx as i32 - sw_sz) / 2).max(1);
            fb.fill_rect(cur_lx, sw_y, sw_sz, sw_sz, col);
            cur_lx -= sc(14);
        }

        let title_max_w = (cur_lx - (x + sc(16)) - sc(8)).max(sc(140));
        let chart_title = match &self.snap.pm_table {
            Some(pm) => format!(
                "Real-Time Telemetry History (SMU PM Table 0x{:08X})",
                pm.pm_version
            ),
            None => "Real-Time Telemetry History (SMU PM Table)".to_string(),
        };
        fb.draw_text_fit(
            x + sc(16),
            y + sc(8),
            title_max_w,
            &chart_title,
            COL_TEXT_MAIN,
            fpx(14.5).min((18.5 * s).max(11.0) as f64),
            min_fpx,
            true,
            false,
        );

        let gx = x + sc(46);
        let gy = y + sc(36);
        let gw = (w - sc(62)).max(sc(100));
        let gh = (h - sc(48)).max(sc(50));
        fb.fill_rect(gx, gy, gw, gh, COL_BG_INPUT);
        fb.stroke_rect_thick(gx, gy, gw, gh, bdr, COL_BORDER);

        let axis_fpx = (11.5 * s as f64).max(9.5);
        for step in [0, 30, 60, 90, 120] {
            let ly = gy + gh - (step * gh) / 120;
            fb.fill_rect(gx, ly, gw, bdr, 0x1E2430);
            fb.draw_text_fit(
                x + sc(8),
                ly - sc(6),
                sc(34),
                &format!("{:>3}", step),
                COL_TEXT_MUTED,
                axis_fpx,
                8.5,
                true,
                true,
            );
        }

        let line_w = ((2.2 * s).round() as i32).max(2);
        let n = self.snap.history.len();
        if n >= 2 {
            for i in 0..(n - 1) {
                let p0 = &self.snap.history[i];
                let p1 = &self.snap.history[i + 1];
                let x0 = gx + ((i as i32) * gw) / ((n - 1) as i32);
                let x1 = gx + (((i + 1) as i32) * gw) / ((n - 1) as i32);

                let map_y = |v: f32| -> i32 {
                    let clamped = v.clamp(0.0, 120.0);
                    gy + gh - ((clamped / 120.0) * (gh as f32)).round() as i32
                };

                fb.draw_line_width(
                    x0,
                    map_y(p0.tctl_limit_c),
                    x1,
                    map_y(p1.tctl_limit_c),
                    0x7F1D1D,
                    bdr,
                );
                fb.draw_line_width(
                    x0,
                    map_y(p0.tccd1_c),
                    x1,
                    map_y(p1.tccd1_c),
                    COL_ROSE,
                    line_w,
                );
                fb.draw_line_width(x0, map_y(p0.ppt_w), x1, map_y(p1.ppt_w), COL_CYAN, line_w);
                fb.draw_line_width(
                    x0,
                    map_y(p0.max_freq_mhz as f32 / 100.0),
                    x1,
                    map_y(p1.max_freq_mhz as f32 / 100.0),
                    COL_EMERALD,
                    line_w,
                );
                fb.draw_line_width(
                    x0,
                    map_y(p0.tctl_c),
                    x1,
                    map_y(p1.tctl_c),
                    COL_AMBER,
                    line_w,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_cores_panel(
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

        let per_core_ok = self.per_core_co_supported();
        let cppc_col = if per_core_ok { COL_GOLD } else { COL_BORDER };
        let cppc_tcol = if per_core_ok {
            COL_GOLD
        } else {
            COL_TEXT_MUTED
        };
        self.draw_button_scaled(
            fb,
            x + w - sc(258),
            y + sc(6),
            sc(122),
            sc(26),
            "CPPC Tiered",
            fpx(13.0).min(row_cap(18.0)),
            COL_BG_CARD_ALT,
            cppc_col,
            cppc_tcol,
            s,
            UiAction::Preset("cppc_tiered"),
        );
        self.draw_button_scaled(
            fb,
            x + w - sc(126),
            y + sc(6),
            sc(112),
            sc(26),
            "Daily (-10)",
            fpx(13.0).min(row_cap(18.0)),
            COL_BG_CARD_ALT,
            COL_EMERALD,
            COL_EMERALD,
            s,
            UiAction::Preset("daily"),
        );

        let ac_minus_x = x + w - sc(502);
        let all_co = self.staged_all_co;
        self.draw_button_scaled(
            fb,
            ac_minus_x,
            y + sc(6),
            sc(28),
            sc(26),
            "-",
            fpx(15.0).min(row_cap(19.0)),
            COL_BG_CARD_ALT,
            COL_BORDER,
            COL_TEXT_MAIN,
            s,
            UiAction::StepAllCores(-1),
        );
        self.draw_slider(
            fb,
            ac_minus_x + sc(34),
            y + sc(6),
            sc(118),
            sc(26),
            all_co as i32,
            -50,
            10,
            COL_PURPLE,
            s,
            UiAction::AllCoresSlider,
        );
        self.draw_button_scaled(
            fb,
            ac_minus_x + sc(158),
            y + sc(6),
            sc(28),
            sc(26),
            "+",
            fpx(15.0).min(row_cap(19.0)),
            COL_BG_CARD_ALT,
            COL_BORDER,
            COL_TEXT_MAIN,
            s,
            UiAction::StepAllCores(1),
        );
        let all_co_lbl = if self.staged_co_set {
            format!("{:+}", all_co)
        } else {
            "BIOS".to_string()
        };
        self.draw_button_scaled(
            fb,
            ac_minus_x + sc(192),
            y + sc(6),
            sc(46),
            sc(26),
            &all_co_lbl,
            fpx(12.5).min(row_cap(17.0)),
            COL_BG_CARD_ALT,
            if self.staged_co_set {
                COL_PURPLE
            } else {
                COL_BORDER
            },
            if self.staged_co_set {
                COL_PURPLE
            } else {
                COL_TEXT_MUTED
            },
            s,
            UiAction::ToggleCo,
        );

        let ac_lbl_w = sc(78);
        let ac_lbl_x = ac_minus_x - ac_lbl_w - sc(6);
        fb.draw_text_fit(
            ac_lbl_x,
            y + sc(10),
            ac_lbl_w,
            "All Cores:",
            COL_TEXT_MUTED,
            fpx(13.0).min(row_cap(18.0)),
            min_fpx,
            true,
            false,
        );

        let num_cores = self.snap.cores.len().max(1);
        let hdr_max_w = (ac_lbl_x - (x + sc(16)) - sc(12)).max(sc(120));
        let co_hdr = if per_core_ok {
            format!("Per-Core PBO Curve Optimizer ({}C, -50 .. +10)", num_cores)
        } else {
            format!(
                "All-Core PBO Curve Optimizer ({}C — 6C/CCD: Use All Cores)",
                num_cores
            )
        };
        fb.draw_text_fit(
            x + sc(16),
            y + sc(9),
            hdr_max_w,
            &co_hdr,
            COL_TEXT_MAIN,
            fpx(15.0).min(row_cap(19.5)),
            min_fpx,
            true,
            false,
        );

        let cols: i32 = if num_cores > 8 { 4 } else { 2 };
        let cols_usize = cols as usize;
        let rows = ((num_cores + cols_usize - 1) / cols_usize).max(1) as i32;
        let pad_x = if cols > 2 { sc(10) } else { sc(12) };
        let col_gap = if cols > 2 { sc(8) } else { sc(12) };
        let row_gap = sc(6);
        let card_w = (w - 2 * pad_x - (cols - 1) * col_gap) / cols;
        let card_h = ((h - sc(44) - (rows - 1) * row_gap) / rows).max(sc(36));

        let mut unique_ranks: Vec<u32> = self
            .snap
            .cores
            .iter()
            .map(|c| c.cppc_ranking)
            .filter(|&r| r > 0)
            .collect();
        unique_ranks.sort_unstable_by(|a, b| b.cmp(a));
        unique_ranks.dedup();
        let (gold_rank, silver_rank) = if unique_ranks.len() >= 2 {
            (
                Some(unique_ranks[0]),
                if unique_ranks.len() >= 3 {
                    Some(unique_ranks[1])
                } else {
                    None
                },
            )
        } else {
            (None, None)
        };

        let cores_clone = self.snap.cores.clone();
        for c in &cores_clone {
            let idx = c.core_id;
            let col = (idx % cols_usize) as i32;
            let row = (idx / cols_usize) as i32;
            let cx = x + pad_x + col * (card_w + col_gap);
            let cy = y + sc(38) + row * (card_h + row_gap);

            let is_gold = c.cppc_ranking > 0 && Some(c.cppc_ranking) == gold_rank;
            let is_silver = c.cppc_ranking > 0 && Some(c.cppc_ranking) == silver_rank;
            let staged_opt = self.staged_offsets.get(idx).copied().flatten();
            let slider_val = staged_opt.unwrap_or(0);
            let live_differs = Self::core_live_differs_from_effective(c.live_co_opt, staged_opt);
            let border_col = if live_differs {
                COL_AMBER
            } else if is_gold {
                COL_GOLD
            } else if is_silver {
                COL_SILVER
            } else {
                COL_BORDER
            };

            fb.draw_card_thick(cx, cy, card_w, card_h, COL_BG_CARD_ALT, border_col, bdr);
            fb.fill_rect(cx, cy, sc(5).max(3), card_h, border_col);

            let ctrl_h = sc(24).min((card_h * 38) / 100).max(sc(14));
            let sy = cy + card_h - ctrl_h - sc(5).max(2);
            let top_pad = sc(5).max(2);
            let text_band_h = (sy - (cy + top_pad)).max(sc(20));
            let line_cap_px = ((text_band_h - sc(4).max(2)) / 2).max(9) as f64;
            let card_min_fpx = min_fpx.min(line_cap_px);
            let in_l = if cols > 2 { sc(10) } else { sc(14) };
            let in_r = if cols > 2 { sc(8) } else { sc(12) };

            let tier_col = if is_gold {
                COL_GOLD
            } else if is_silver {
                COL_SILVER
            } else {
                COL_TEXT_MUTED
            };
            let tier_short = if cols > 2 {
                if is_gold {
                    format!("CPPC {}•G1", c.cppc_ranking)
                } else if is_silver {
                    format!("CPPC {}•S3", c.cppc_ranking)
                } else {
                    format!("CPPC {}", c.cppc_ranking)
                }
            } else if is_gold {
                format!("CPPC {} • Gold #1", c.cppc_ranking)
            } else if is_silver {
                format!("CPPC {} • Silver #3", c.cppc_ranking)
            } else {
                format!("CPPC {} ({})", c.cppc_ranking, c.recommended_co)
            };
            let max_tier_w = (card_w * if cols > 2 { 42 } else { 48 }) / 100;
            let tier_fpx = fpx(if cols > 2 { 11.5 } else { 12.5 }).min(line_cap_px);
            let tw0 = fb.measure_text_px(&tier_short, tier_fpx, true, false);
            let tier_eff_px = if tw0 > max_tier_w {
                (tier_fpx * (max_tier_w as f64) / (tw0.max(1) as f64)).max(card_min_fpx)
            } else {
                tier_fpx
            };
            let tier_w = fb
                .measure_text_px(&tier_short, tier_eff_px, true, false)
                .min(max_tier_w);
            let tier_x = cx + card_w - tier_w - in_r;
            fb.draw_text_fit(
                tier_x,
                cy + top_pad,
                max_tier_w,
                &tier_short,
                tier_col,
                tier_eff_px,
                card_min_fpx,
                true,
                false,
            );

            let core_title_max_w = (tier_x - (cx + in_l) - sc(6)).max(sc(28));
            let core_title = if cols > 2 {
                format!("Core {} ({})", idx, c.threads)
            } else {
                format!("Core {} (cpu {})", idx, c.threads)
            };
            fb.draw_text_fit(
                cx + in_l,
                cy + top_pad,
                core_title_max_w,
                &core_title,
                COL_TEXT_MAIN,
                fpx(if cols > 2 { 13.0 } else { 14.5 }).min(line_cap_px),
                card_min_fpx,
                true,
                false,
            );

            let telem_y = cy + top_pad + (text_band_h / 2) + sc(1).max(1);
            let live_co_str = c
                .live_co_opt
                .map(|v| format!("{:+}", v))
                .unwrap_or_else(|| "n/a".to_string());
            let cfg_co_str = c
                .saved_co_opt
                .map(|v| format!("{:+}", v))
                .unwrap_or_else(|| "BIOS".to_string());
            let telem_str = if cols > 2 {
                format!(
                    "{}MHz {:.0}°C {:.2}V L:{} ({})",
                    c.cur_freq_mhz, c.temp_c, c.voltage_v, live_co_str, cfg_co_str
                )
            } else {
                format!(
                    "{:>4} MHz | {:>4.1}°C | {:.3}V | {:>4.1}W | Live {} (Cfg {})",
                    c.cur_freq_mhz, c.temp_c, c.voltage_v, c.power_w, live_co_str, cfg_co_str
                )
            };
            fb.draw_text_fit(
                cx + in_l,
                telem_y,
                card_w - in_l - in_r,
                &telem_str,
                COL_TEXT_MUTED,
                fpx(if cols > 2 { 11.5 } else { 12.5 }).min(line_cap_px),
                card_min_fpx,
                false,
                true,
            );

            let step_w = if cols > 2 { sc(22) } else { sc(28) };
            let toggle_w = if cols > 2 { sc(44) } else { sc(56) };
            let ctrl_gap = if cols > 2 { sc(4) } else { sc(6) };
            let minus_x = cx + in_l;
            let toggle_x = cx + card_w - in_r - toggle_w;
            let plus_x = toggle_x - ctrl_gap - step_w;
            let slider_x = minus_x + step_w + ctrl_gap;
            let slider_w = (plus_x - ctrl_gap - slider_x).max(sc(20));

            self.draw_button_scaled(
                fb,
                minus_x,
                sy,
                step_w,
                ctrl_h,
                "-",
                fpx(15.0).min(row_cap(19.0)),
                COL_BG_CARD,
                COL_BORDER,
                COL_TEXT_MAIN,
                s,
                UiAction::StepCore(idx, -1),
            );
            self.draw_slider(
                fb,
                slider_x,
                sy,
                slider_w,
                ctrl_h,
                slider_val as i32,
                -50,
                10,
                COL_CYAN,
                s,
                UiAction::CoreSlider(idx),
            );
            self.draw_button_scaled(
                fb,
                plus_x,
                sy,
                step_w,
                ctrl_h,
                "+",
                fpx(15.0).min(row_cap(19.0)),
                COL_BG_CARD,
                COL_BORDER,
                COL_TEXT_MAIN,
                s,
                UiAction::StepCore(idx, 1),
            );
            let core_co_lbl = match staged_opt {
                Some(v) => format!("{:+}", v),
                None => "BIOS".to_string(),
            };
            let toggle_col = if staged_opt.is_some() {
                COL_CYAN
            } else if live_differs {
                COL_AMBER
            } else {
                COL_BORDER
            };
            let toggle_text_col = if staged_opt.is_some() {
                COL_CYAN
            } else if live_differs {
                COL_AMBER
            } else {
                COL_TEXT_MUTED
            };
            self.draw_button_scaled(
                fb,
                toggle_x,
                sy,
                toggle_w,
                ctrl_h,
                &core_co_lbl,
                fpx(12.5).min(row_cap(17.0)),
                COL_BG_CARD,
                toggle_col,
                toggle_text_col,
                s,
                UiAction::ToggleCoreCo(idx),
            );
        }
    }
}
