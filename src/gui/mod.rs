pub mod canvas;
pub mod panels;
pub mod state;

use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
use std::path::Path;
use std::ptr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub use canvas::{Framebuffer, BASE_WIN_H, BASE_WIN_W};
pub use state::{ActiveTab, GuiEffect, NativeGuiState};
#[cfg(test)]
use canvas::TextBox;
#[cfg(test)]
use state::{ClickRegion, UiAction};

use crate::config::CpuAdjustConfig;
use crate::server::{BackendClient, SystemSnapshot, DEFAULT_HTTP_ADDR};
use crate::smu::{
    apply_config, is_effective_root, ApplyResult, DirectApplyLockOutcome, RyzenSmu,
};

use canvas::{APP_ICON_64_ARGB, COL_BG_BASE, COL_BORDER};

type Display = c_void;
type Window = c_ulong;
type GC = *mut c_void;
type Atom = c_ulong;
type Visual = c_void;

const EXPOSURE_MASK: c_long = 1 << 15;
const KEY_PRESS_MASK: c_long = 1 << 0;
const BUTTON_PRESS_MASK: c_long = 1 << 2;
const BUTTON_RELEASE_MASK: c_long = 1 << 3;
const POINTER_MOTION_MASK: c_long = 1 << 6;
const STRUCTURE_NOTIFY_MASK: c_long = 1 << 17;

const KEY_PRESS: c_int = 2;
const BUTTON_PRESS: c_int = 4;
const BUTTON_RELEASE: c_int = 5;
const MOTION_NOTIFY: c_int = 6;
const EXPOSE: c_int = 12;
const CONFIGURE_NOTIFY: c_int = 22;
const CLIENT_MESSAGE: c_int = 33;

const ZPIXMAP: c_int = 2;
const LSB_FIRST: c_int = 0;

#[repr(C)]
struct XImage {
    width: c_int,
    height: c_int,
    xoffset: c_int,
    format: c_int,
    data: *mut c_char,
    byte_order: c_int,
    bitmap_unit: c_int,
    bitmap_bit_order: c_int,
    bitmap_pad: c_int,
    depth: c_int,
    bytes_per_line: c_int,
    bits_per_pixel: c_int,
    red_mask: c_ulong,
    green_mask: c_ulong,
    blue_mask: c_ulong,
    obdata: *mut c_char,
    f: [*mut c_void; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XKeyEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: Window,
    root: Window,
    subwindow: Window,
    time: c_ulong,
    x: c_int,
    y: c_int,
    x_root: c_int,
    y_root: c_int,
    state: c_uint,
    keycode: c_uint,
    same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XButtonEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: Window,
    root: Window,
    subwindow: Window,
    time: c_ulong,
    x: c_int,
    y: c_int,
    x_root: c_int,
    y_root: c_int,
    state: c_uint,
    button: c_uint,
    same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XMotionEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: Window,
    root: Window,
    subwindow: Window,
    time: c_ulong,
    x: c_int,
    y: c_int,
    x_root: c_int,
    y_root: c_int,
    state: c_uint,
    is_hint: c_char,
    same_screen: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XConfigureEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    event: Window,
    window: Window,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    border_width: c_int,
    above: Window,
    override_redirect: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct XClientMessageEvent {
    type_: c_int,
    serial: c_ulong,
    send_event: c_int,
    display: *mut Display,
    window: Window,
    message_type: Atom,
    format: c_int,
    data_l: [c_long; 5],
}

#[repr(C)]
union XEvent {
    type_: c_int,
    key: XKeyEvent,
    button: XButtonEvent,
    motion: XMotionEvent,
    configure: XConfigureEvent,
    client: XClientMessageEvent,
    pad: [c_long; 24],
}

const P_SIZE: c_long = 1 << 3;
const P_MIN_SIZE: c_long = 1 << 4;
const XA_CARDINAL: Atom = 6;
const PROP_MODE_REPLACE: c_int = 0;

#[repr(C)]
struct XClassHint {
    res_name: *mut c_char,
    res_class: *mut c_char,
}

#[repr(C)]
#[derive(Default)]
struct XSizeHints {
    flags: c_long,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    min_width: c_int,
    min_height: c_int,
    max_width: c_int,
    max_height: c_int,
    width_inc: c_int,
    height_inc: c_int,
    min_aspect_x: c_int,
    min_aspect_y: c_int,
    max_aspect_x: c_int,
    max_aspect_y: c_int,
    base_width: c_int,
    base_height: c_int,
    win_gravity: c_int,
}

#[link(name = "X11")]
extern "C" {
    fn XOpenDisplay(display_name: *const c_char) -> *mut Display;
    fn XCloseDisplay(display: *mut Display) -> c_int;
    fn XDefaultScreen(display: *mut Display) -> c_int;
    fn XDisplayWidth(display: *mut Display, screen_number: c_int) -> c_int;
    fn XDisplayHeight(display: *mut Display, screen_number: c_int) -> c_int;
    fn XResourceManagerString(display: *mut Display) -> *const c_char;
    fn XRootWindow(display: *mut Display, screen_number: c_int) -> Window;
    fn XDefaultVisual(display: *mut Display, screen_number: c_int) -> *mut Visual;
    fn XDefaultDepth(display: *mut Display, screen_number: c_int) -> c_int;
    fn XDefaultGC(display: *mut Display, screen_number: c_int) -> GC;
    fn XCreateSimpleWindow(
        display: *mut Display,
        parent: Window,
        x: c_int,
        y: c_int,
        width: c_uint,
        height: c_uint,
        border_width: c_uint,
        border: c_ulong,
        background: c_ulong,
    ) -> Window;
    fn XStoreName(display: *mut Display, w: Window, window_name: *const c_char) -> c_int;
    fn XSetClassHint(display: *mut Display, w: Window, class_hints: *mut XClassHint) -> c_int;
    fn XSetWMNormalHints(display: *mut Display, w: Window, hints: *mut XSizeHints);
    fn XChangeProperty(
        display: *mut Display,
        w: Window,
        property: Atom,
        type_: Atom,
        format: c_int,
        mode: c_int,
        data: *const u8,
        nelements: c_int,
    ) -> c_int;
    fn XSelectInput(display: *mut Display, w: Window, event_mask: c_long) -> c_int;
    fn XMapWindow(display: *mut Display, w: Window) -> c_int;
    fn XDestroyWindow(display: *mut Display, w: Window) -> c_int;
    fn XPending(display: *mut Display) -> c_int;
    fn XNextEvent(display: *mut Display, event_return: *mut XEvent) -> c_int;
    fn XInternAtom(display: *mut Display, atom_name: *const c_char, only_if_exists: c_int) -> Atom;
    fn XSetWMProtocols(
        display: *mut Display,
        w: Window,
        protocols: *mut Atom,
        count: c_int,
    ) -> c_int;
    fn XInitImage(image: *mut XImage) -> c_int;
    fn XPutImage(
        display: *mut Display,
        d: Window,
        gc: GC,
        image: *mut XImage,
        src_x: c_int,
        src_y: c_int,
        dest_x: c_int,
        dest_y: c_int,
        width: c_uint,
        height: c_uint,
    ) -> c_int;
    fn XFlush(display: *mut Display) -> c_int;
    fn XLookupKeysym(key_event: *mut XKeyEvent, index: c_int) -> c_ulong;
}

/// Pure window-size and scale computation for X11 startup (#8).
/// Never calls `usize::clamp` with `min > max`, and supports small screens (`800x600`, `1024x768`,
/// `1280x720`, `1366x768`, `1440x900`, `1600x900`) by scaling down when `90%` of the screen is
/// smaller than `BASE_WIN_W x BASE_WIN_H` (`1380x860`).
pub fn compute_initial_window_geometry(
    raw_screen_w: c_int,
    raw_screen_h: c_int,
    xft_dpi: f32,
    env_scale: Option<f32>,
) -> (f32, usize, usize, c_int, c_int) {
    let screen_w = raw_screen_w.max(640) as usize;
    let screen_h = raw_screen_h.max(480) as usize;

    let init_scale = if let Some(parsed) = env_scale.filter(|v| (0.75..=4.0).contains(v)) {
        parsed
    } else {
        let dpi = if (72.0..=480.0).contains(&xft_dpi) {
            xft_dpi
        } else {
            96.0
        };
        let dpi_scale = (dpi / 96.0).max(0.75);
        let res_scale_w = (screen_w as f32 * 0.65) / (BASE_WIN_W as f32);
        let res_scale_h = (screen_h as f32 * 0.68) / (BASE_WIN_H as f32);
        let res_scale = res_scale_w.min(res_scale_h).max(0.75);
        dpi_scale.max(res_scale).max(0.75).min(3.2)
    };

    let max_w = ((screen_w * 92) / 100).max(760).min(screen_w);
    let max_h = ((screen_h * 90) / 100).max(560).min(screen_h);
    let min_w = BASE_WIN_W.min(max_w);
    let min_h = BASE_WIN_H.min(max_h);
    let want_w = (BASE_WIN_W as f32 * init_scale).round() as usize;
    let want_h = (BASE_WIN_H as f32 * init_scale).round() as usize;
    let init_w = want_w.max(min_w).min(max_w);
    let init_h = want_h.max(min_h).min(max_h);
    let pos_x = ((screen_w.saturating_sub(init_w)) / 2) as c_int;
    let pos_y = ((screen_h.saturating_sub(init_h)) / 2) as c_int;
    (init_scale, init_w, init_h, pos_x, pos_y)
}

unsafe fn detect_display_geometry(
    display: *mut Display,
    screen: c_int,
) -> (f32, usize, usize, c_int, c_int) {
    let raw_w = XDisplayWidth(display, screen);
    let raw_h = XDisplayHeight(display, screen);
    let env_scale = std::env::var("CPU_ADJUST_SCALE")
        .ok()
        .and_then(|v| v.parse::<f32>().ok());

    let mut xft_dpi = 96.0f32;
    let rms = XResourceManagerString(display);
    if !rms.is_null() {
        let rms_str = std::ffi::CStr::from_ptr(rms).to_string_lossy();
        for line in rms_str.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("Xft.dpi:") {
                if let Ok(v) = rest.trim().parse::<f32>() {
                    if (72.0..=480.0).contains(&v) {
                        xft_dpi = v;
                    }
                }
            }
        }
    }

    compute_initial_window_geometry(raw_w, raw_h, xft_dpi, env_scale)
}

enum WorkerCmd {
    RefreshNow,
    SavedConfig,
    Shutdown,
}

enum WorkerMsg {
    Snapshot(SystemSnapshot),
    LocalApplyResult(ApplyResult),
}

fn send_worker_cmd(tx: &mpsc::Sender<WorkerCmd>, effect: GuiEffect) {
    match effect {
        GuiEffect::None => {}
        GuiEffect::SavedConfig => {
            let _ = tx.send(WorkerCmd::SavedConfig);
        }
        GuiEffect::RefreshNow => {
            let _ = tx.send(WorkerCmd::RefreshNow);
        }
    }
}

/// Runs the native Rust X11 GUI window.
/// The GUI writes configuration changes atomically to `config_path` and polls
/// the local read-only daemon on a background worker thread so the X11 render
/// loop never blocks on network or sysfs I/O.
pub fn run_gui(smu: &RyzenSmu, config_path: &Path) -> Result<(), String> {
    unsafe {
        let display = XOpenDisplay(ptr::null());
        if display.is_null() {
            println!(
                "[cpu-adjust] No X11 display detected; falling back to interactive TUI..."
            );
            return crate::tui::run_tui(smu, config_path);
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let (msg_tx, msg_rx) = mpsc::channel::<WorkerMsg>();

        let worker_smu = smu.clone();
        let worker_cfg_path = config_path.to_path_buf();
        let worker_addr = std::env::var("CPU_ADJUST_ADDR")
            .unwrap_or_else(|_| DEFAULT_HTTP_ADDR.to_string());
        let worker_spawn_res = thread::Builder::new()
            .name("cpu-adjust-gui-poller".to_string())
            .spawn(move || {
                let client = BackendClient::new(&worker_addr, worker_smu.clone(), &worker_cfg_path);
                let init_snap = client.fetch_snapshot();
                if msg_tx.send(WorkerMsg::Snapshot(init_snap)).is_err() {
                    return;
                }

                loop {
                    match cmd_rx.recv_timeout(Duration::from_millis(1000)) {
                        Ok(WorkerCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                            break;
                        }
                        Ok(WorkerCmd::RefreshNow)
                        | Err(mpsc::RecvTimeoutError::Timeout) => {
                            let snap = client.fetch_snapshot();
                            if msg_tx.send(WorkerMsg::Snapshot(snap)).is_err() {
                                break;
                            }
                        }
                        Ok(WorkerCmd::SavedConfig) => {
                            let snap = client.fetch_snapshot();
                            if !snap.from_daemon && is_effective_root() {
                                if let Ok(cfg) = CpuAdjustConfig::load_from_path(&worker_cfg_path) {
                                    // Round 5 Fix 3 (#3) & Round 6 Fix 2: narrow the direct-apply lock scope
                                    // strictly to `apply_config` and record the direct-apply outcome in `client`.
                                    if let DirectApplyLockOutcome::Acquired(lock) =
                                        worker_smu.acquire_direct_apply_lock()
                                    {
                                        let res = apply_config(&worker_smu, &cfg);
                                        drop(lock);
                                        client.record_direct_apply(&res);
                                        let refreshed = client.fetch_snapshot();
                                        let _ = msg_tx.send(WorkerMsg::Snapshot(refreshed));
                                        if msg_tx.send(WorkerMsg::LocalApplyResult(res)).is_err() {
                                            break;
                                        }
                                        continue;
                                    }
                                }
                            }
                            if msg_tx.send(WorkerMsg::Snapshot(snap)).is_err() {
                                break;
                            }
                        }
                    }
                }
            });

        let screen = XDefaultScreen(display);
        let root = XRootWindow(display, screen);
        let _visual = XDefaultVisual(display, screen);
        let depth = XDefaultDepth(display, screen);
        let gc = XDefaultGC(display, screen);

        let (_init_scale, init_w, init_h, pos_x, pos_y) = detect_display_geometry(display, screen);

        let win = XCreateSimpleWindow(
            display,
            root,
            pos_x,
            pos_y,
            init_w as c_uint,
            init_h as c_uint,
            0,
            COL_BORDER as c_ulong,
            COL_BG_BASE as c_ulong,
        );

        let title =
            CString::new("CPUAdjust - AMD Ryzen SMU, P-State & Curve Optimizer Control").unwrap();
        XStoreName(display, win, title.as_ptr());

        let res_name = CString::new("cpu-adjust").unwrap();
        let res_class = CString::new("CPUAdjust").unwrap();
        let mut class_hint = XClassHint {
            res_name: res_name.as_ptr() as *mut c_char,
            res_class: res_class.as_ptr() as *mut c_char,
        };
        XSetClassHint(display, win, &mut class_hint);

        let net_wm_icon_name = CString::new("_NET_WM_ICON").unwrap();
        let net_wm_icon_atom = XInternAtom(display, net_wm_icon_name.as_ptr(), 0);
        if net_wm_icon_atom != 0 {
            let mut icon_cardinals: Vec<c_ulong> = Vec::with_capacity(2 + 64 * 64);
            icon_cardinals.push(64);
            icon_cardinals.push(64);
            for chunk in APP_ICON_64_ARGB.chunks_exact(4) {
                let argb = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                icon_cardinals.push(argb as c_ulong);
            }
            XChangeProperty(
                display,
                win,
                net_wm_icon_atom,
                XA_CARDINAL,
                32,
                PROP_MODE_REPLACE,
                icon_cardinals.as_ptr() as *const u8,
                icon_cardinals.len() as c_int,
            );
        }

        let mut size_hints = XSizeHints {
            flags: P_SIZE | P_MIN_SIZE,
            width: init_w as c_int,
            height: init_h as c_int,
            min_width: 760.min(init_w) as c_int,
            min_height: 560.min(init_h) as c_int,
            ..Default::default()
        };
        XSetWMNormalHints(display, win, &mut size_hints);

        let wm_delete_name = CString::new("WM_DELETE_WINDOW").unwrap();
        let mut wm_delete = XInternAtom(display, wm_delete_name.as_ptr(), 0);
        XSetWMProtocols(display, win, &mut wm_delete, 1);

        XSelectInput(
            display,
            win,
            EXPOSURE_MASK
                | KEY_PRESS_MASK
                | BUTTON_PRESS_MASK
                | BUTTON_RELEASE_MASK
                | POINTER_MOTION_MASK
                | STRUCTURE_NOTIFY_MASK,
        );
        XMapWindow(display, win);

        let mut fb = Framebuffer::new(init_w, init_h);
        let mut ximg = XImage {
            width: init_w as c_int,
            height: init_h as c_int,
            xoffset: 0,
            format: ZPIXMAP,
            data: fb.as_mut_byte_ptr(),
            byte_order: LSB_FIRST,
            bitmap_unit: 32,
            bitmap_bit_order: LSB_FIRST,
            bitmap_pad: 32,
            depth,
            bytes_per_line: (init_w * 4) as c_int,
            bits_per_pixel: 32,
            red_mask: 0x00FF_0000,
            green_mask: 0x0000_FF00,
            blue_mask: 0x0000_00FF,
            obdata: ptr::null_mut(),
            f: [ptr::null_mut(); 16],
        };
        XInitImage(&mut ximg);

        let initial_snap = match msg_rx.recv_timeout(Duration::from_millis(350)) {
            Ok(WorkerMsg::Snapshot(s)) => s,
            _ => SystemSnapshot::placeholder(config_path),
        };
        let mut gui_state = NativeGuiState::from_snapshot_with_paths(
            initial_snap,
            config_path.to_path_buf(),
            smu.cpu_dir.clone(),
        );
        if let Err(e) = worker_spawn_res {
            let err_msg = format!("Error: failed to spawn GUI telemetry poller thread ({})", e);
            gui_state.sticky_local_error = Some(err_msg.clone());
            gui_state.status_banner = err_msg;
            gui_state.status_is_err = true;
        }
        let mut worker_disconnected_reported = false;
        let mut needs_redraw = true;
        let mut running = true;

        while running {
            while XPending(display) > 0 {
                let mut ev = XEvent { pad: [0; 24] };
                XNextEvent(display, &mut ev);
                match ev.type_ {
                    EXPOSE => {
                        needs_redraw = true;
                    }
                    CONFIGURE_NOTIFY => {
                        let nw = (ev.configure.width.max(760)) as usize;
                        let nh = (ev.configure.height.max(560)) as usize;
                        if nw != fb.width || nh != fb.height {
                            fb = Framebuffer::new(nw, nh);
                            ximg.width = nw as c_int;
                            ximg.height = nh as c_int;
                            ximg.bytes_per_line = (nw * 4) as c_int;
                            ximg.data = fb.as_mut_byte_ptr();
                            XInitImage(&mut ximg);
                            needs_redraw = true;
                        }
                    }
                    CLIENT_MESSAGE => {
                        if (ev.client.data_l[0] as Atom) == wm_delete {
                            running = false;
                        }
                    }
                    KEY_PRESS => {
                        let keysym = XLookupKeysym(&mut ev.key, 0);
                        match keysym {
                            0x0071 | 0x0051 | 0xFF1B => {
                                running = false;
                            }
                            0x0031 => {
                                gui_state.tab = ActiveTab::Dashboard;
                                gui_state.show_setup_guide = false;
                                needs_redraw = true;
                            }
                            0x0032 => {
                                gui_state.tab = ActiveTab::LimitsAndPresets;
                                gui_state.show_setup_guide = false;
                                needs_redraw = true;
                            }
                            0x0033 => {
                                gui_state.tab = ActiveTab::AmdPstate;
                                gui_state.show_setup_guide = false;
                                needs_redraw = true;
                            }
                            0x0034 => {
                                gui_state.tab = ActiveTab::SmuAdvanced;
                                gui_state.show_setup_guide = false;
                                needs_redraw = true;
                            }
                            0x0035 => {
                                gui_state.tab = ActiveTab::IgpuDpm;
                                gui_state.show_setup_guide = false;
                                needs_redraw = true;
                            }
                            0x002B | 0x003D | 0xFFAB => {
                                gui_state.font_zoom =
                                    (gui_state.font_zoom + 0.1).clamp(0.75, 1.65);
                                needs_redraw = true;
                            }
                            0x002D | 0xFFAD => {
                                gui_state.font_zoom =
                                    (gui_state.font_zoom - 0.1).clamp(0.75, 1.65);
                                needs_redraw = true;
                            }
                            0x0030 => {
                                gui_state.font_zoom = 1.0;
                                needs_redraw = true;
                            }
                            0x0073 | 0x0053 | 0x0061 | 0x0041 => {
                                let eff = gui_state.commit_staged();
                                send_worker_cmd(&cmd_tx, eff);
                                needs_redraw = true;
                            }
                            0x0072 | 0x0052 => {
                                let eff = gui_state.trigger_action(state::UiAction::ReloadLive);
                                send_worker_cmd(&cmd_tx, eff);
                                needs_redraw = true;
                            }
                            _ => {}
                        }
                    }
                    BUTTON_PRESS => {
                        if ev.button.button == 1 {
                            let eff = gui_state.handle_click(ev.button.x, ev.button.y);
                            send_worker_cmd(&cmd_tx, eff);
                            needs_redraw = true;
                        } else if ev.button.button == 4 {
                            if gui_state.handle_scroll(ev.button.x, ev.button.y, 1) {
                                needs_redraw = true;
                            }
                        } else if ev.button.button == 5 {
                            if gui_state.handle_scroll(ev.button.x, ev.button.y, -1) {
                                needs_redraw = true;
                            }
                        }
                    }
                    BUTTON_RELEASE => {
                        if ev.button.button == 1 {
                            gui_state.dragging_slider = None;
                        }
                    }
                    MOTION_NOTIFY => {
                        if let Some((act, sx, sw)) = gui_state.dragging_slider {
                            gui_state.apply_slider_drag(act, ev.motion.x, sx, sw);
                            needs_redraw = true;
                        }
                    }
                    _ => {}
                }
            }

            loop {
                match msg_rx.try_recv() {
                    Ok(WorkerMsg::Snapshot(snap)) => {
                        gui_state.sync_from_snapshot(snap);
                        needs_redraw = true;
                    }
                    Ok(WorkerMsg::LocalApplyResult(res)) => {
                        if res.is_ok() {
                            gui_state.snap.applied_config_mtime_ms = gui_state.last_saved_mtime_ms;
                            gui_state.snap.apply_status = "ok".to_string();
                            gui_state.snap.apply_errors = res.warnings.clone();
                            gui_state.status_banner = if res.warnings.is_empty() {
                                format!(
                                    "Saved and applied directly as root ({})",
                                    gui_state.config_path.display()
                                )
                            } else {
                                format!(
                                    "Saved and applied directly as root ({})",
                                    res.warnings.join("; ")
                                )
                            };
                            gui_state.status_is_err = false;
                        } else {
                            let err = format!("Direct apply reported errors: {}", res.summary());
                            gui_state.sticky_local_error = Some(err.clone());
                            gui_state.status_banner = err;
                            gui_state.status_is_err = true;
                        }
                        needs_redraw = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if !worker_disconnected_reported {
                            worker_disconnected_reported = true;
                            let err =
                                "Error: GUI telemetry poller thread disconnected".to_string();
                            gui_state.sticky_local_error = Some(err.clone());
                            gui_state.status_banner = err;
                            gui_state.status_is_err = true;
                            needs_redraw = true;
                        }
                        break;
                    }
                }
            }

            if needs_redraw {
                gui_state.render(&mut fb);
                ximg.data = fb.as_mut_byte_ptr();
                XPutImage(
                    display,
                    win,
                    gc,
                    &mut ximg,
                    0,
                    0,
                    0,
                    0,
                    fb.width as c_uint,
                    fb.height as c_uint,
                );
                XFlush(display);
                needs_redraw = false;
            }

            thread::sleep(Duration::from_millis(16));
        }

        let _ = cmd_tx.send(WorkerCmd::Shutdown);
        XDestroyWindow(display, win);
        XCloseDisplay(display);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smu::test_support::{populate_fake_sysfs, unique_temp_dir};
    use crate::smu::CODENAME_RAPHAEL;

    fn assert_valid_non_overlapping_regions(regions: &[ClickRegion], win_w: usize, win_h: usize) {
        assert!(!regions.is_empty());
        for (i, a) in regions.iter().enumerate() {
            assert!(a.w > 0 && a.h > 0, "Region {} has non-positive size", i);
            assert!(
                a.x >= 0 && a.y >= 0 && (a.x + a.w) <= win_w as i32 && (a.y + a.h) <= win_h as i32,
                "Region {} ({},{},{},{}) out of window bounds {}x{}",
                i,
                a.x,
                a.y,
                a.w,
                a.h,
                win_w,
                win_h
            );
            for (j, b) in regions.iter().enumerate().skip(i + 1) {
                let overlap_x = a.x < (b.x + b.w) && (a.x + a.w) > b.x;
                let overlap_y = a.y < (b.y + b.h) && (a.y + a.h) > b.y;
                assert!(
                    !(overlap_x && overlap_y),
                    "Regions {} ({},{},{},{}) and {} ({},{},{},{}) overlap at {}x{}",
                    i,
                    a.x,
                    a.y,
                    a.w,
                    a.h,
                    j,
                    b.x,
                    b.y,
                    b.w,
                    b.h,
                    win_w,
                    win_h
                );
            }
        }
    }

    fn assert_valid_non_overlapping_text_boxes(
        text_boxes: &[TextBox],
        regions: &[ClickRegion],
        win_w: usize,
        win_h: usize,
    ) {
        assert!(!text_boxes.is_empty());
        for (i, a) in text_boxes.iter().enumerate() {
            assert!(
                a.x >= 0 && a.y >= 0 && (a.x + a.w) <= win_w as i32 && (a.y + a.h) <= win_h as i32,
                "TextBox {} '{}' ({},{},{},{}) overflows window {}x{}",
                i,
                a.text,
                a.x,
                a.y,
                a.w,
                a.h,
                win_w,
                win_h
            );
            for (j, b) in text_boxes.iter().enumerate().skip(i + 1) {
                let overlap_x = (a.x + 1) < (b.x + b.w - 1) && (a.x + a.w - 1) > (b.x + 1);
                let overlap_y = (a.y + 2) < (b.y + b.h - 2) && (a.y + a.h - 2) > (b.y + 2);
                assert!(
                    !(overlap_x && overlap_y),
                    "TextBoxes {} '{}' ({},{},{},{}) and {} '{}' ({},{},{},{}) overlap at {}x{}",
                    i,
                    a.text,
                    a.x,
                    a.y,
                    a.w,
                    a.h,
                    j,
                    b.text,
                    b.x,
                    b.y,
                    b.w,
                    b.h,
                    win_w,
                    win_h
                );
            }
            for (r_idx, reg) in regions.iter().enumerate() {
                let inside_button = a.x >= reg.x
                    && (a.x + a.w) <= (reg.x + reg.w)
                    && a.y >= (reg.y - 2)
                    && (a.y + a.h) <= (reg.y + reg.h + 2);
                if !inside_button {
                    let overlap_x =
                        (a.x + 1) < (reg.x + reg.w - 1) && (a.x + a.w - 1) > (reg.x + 1);
                    let overlap_y =
                        (a.y + 2) < (reg.y + reg.h - 2) && (a.y + a.h - 2) > (reg.y + 2);
                    assert!(
                        !(overlap_x && overlap_y),
                        "TextBox {} '{}' ({},{},{},{}) collides with ClickRegion {} ({},{},{},{}) at {}x{}",
                        i,
                        a.text,
                        a.x,
                        a.y,
                        a.w,
                        a.h,
                        r_idx,
                        reg.x,
                        reg.y,
                        reg.w,
                        reg.h,
                        win_w,
                        win_h
                    );
                }
            }
        }
    }

    #[test]
    fn test_cairo_antialiased_rendering_into_offscreen_buffer() {
        #[cfg(target_os = "linux")]
        assert!(
            canvas::cairo_api().is_some(),
            "libcairo.so.2 must load on Linux test hosts for anti-aliased rendering"
        );
        let mut text_fb = Framebuffer::new(400, 100);
        text_fb.clear(0x000000);
        let measured = text_fb.measure_text_px("AMD Ryzen 7 7700X", 36.0, true, false);
        assert!(
            measured > 140,
            "Expected positive measured width, got {}",
            measured
        );
        text_fb.draw_text_px(10, 10, "AMD Ryzen 7 7700X", 0xFFFFFF, 36.0, true, false);
        text_fb.flush();
        let lit_pixels = text_fb.pixels().iter().filter(|&&p| (p & 0xFF) > 0).count();
        let aa_pixels = text_fb
            .pixels()
            .iter()
            .filter(|&&p| {
                let c = p & 0xFF;
                c > 0 && c < 255
            })
            .count();
        assert!(
            lit_pixels > 200,
            "Expected rendered glyph pixels, got {}",
            lit_pixels
        );
        #[cfg(target_os = "linux")]
        assert!(
            aa_pixels > 50,
            "Expected Cairo anti-aliased edge pixels, got {}",
            aa_pixels
        );
    }

    #[test]
    fn test_framebuffer_rendering_and_interactions() {
        let root = unique_temp_dir("gui");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");
        let cfg = crate::config::CpuAdjustConfig::default();
        cfg.save_to_path(&cfg_path).unwrap();

        let mut st = crate::server::DaemonSharedState::new(
            smu,
            cfg_path.clone(),
            cfg,
        );
        let mut snap = st.collect_snapshot(true);
        snap.pstate.active = true;
        snap.smu_adv.active = true;
        snap.igpu.active = true;

        let mut gui = NativeGuiState::from_snapshot_with_paths(
            snap,
            cfg_path.clone(),
            root.join("sys/devices/system/cpu"),
        );
        assert_eq!(gui.staged_offsets, vec![None; 8]);
        assert!(!gui.staged_co_set);
        assert_eq!(gui.staged_tctl_max, None);
        assert_eq!(gui.staged_gfx_co, None);
        assert_eq!(gui.staged_pbo_scalar, None);
        assert_eq!(gui.staged_min_freq_mhz, None);
        assert_eq!(gui.staged_max_freq_mhz, None);
        let mut fb = Framebuffer::new(BASE_WIN_W, BASE_WIN_H);

        gui.render(&mut fb);
        assert_valid_non_overlapping_regions(&gui.regions, BASE_WIN_W, BASE_WIN_H);
        assert_valid_non_overlapping_text_boxes(
            &fb.text_boxes,
            &gui.regions,
            BASE_WIN_W,
            BASE_WIN_H,
        );

        // Scrolling on an unset (BIOS) Core 0 slider must NOT activate it (#27).
        let core0_reg = gui
            .regions
            .iter()
            .find(|r| matches!(r.action, UiAction::CoreSlider(0)))
            .copied()
            .expect("Core 0 slider region must exist");
        assert!(!gui.handle_scroll(core0_reg.x + 10, core0_reg.y + 5, -2));
        assert_eq!(gui.staged_offsets[0], None);
        assert!(!gui.has_staged_edits);

        // Stepping Core 0 sets only Core 0 while Cores 1..7 remain None (BIOS) (#14, #32).
        gui.trigger_action(UiAction::StepCore(0, -5));
        assert_eq!(gui.staged_offsets[0], Some(-5));
        assert!(gui.staged_offsets[1..].iter().all(|v| v.is_none()));
        assert!(gui.handle_scroll(core0_reg.x + 10, core0_reg.y + 5, -2));
        assert_eq!(gui.staged_offsets[0], Some(-7));
        assert!(gui.staged_offsets[1..].iter().all(|v| v.is_none()));
        assert!(gui.has_staged_edits);

        // Saving sparse Core 0 edit writes only core_0 = -7 and leaves core_offsets empty (#14).
        let save_reg = gui
            .regions
            .iter()
            .find(|r| matches!(r.action, UiAction::ApplyAndSave))
            .copied()
            .expect("Save Config button must exist");
        let eff = gui.handle_click(save_reg.x + 4, save_reg.y + 4);
        assert_eq!(eff, GuiEffect::SavedConfig);
        let sparse_reloaded = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(sparse_reloaded.all_core_offset, None);
        assert!(sparse_reloaded.core_offsets.is_empty());
        assert_eq!(sparse_reloaded.sparse_core_offsets.get(&0), Some(&-7));
        assert_eq!(sparse_reloaded.sparse_core_offsets.len(), 1);

        // Test slider drag on AllCoresSlider
        let all_reg = gui
            .regions
            .iter()
            .find(|r| matches!(r.action, UiAction::AllCoresSlider))
            .copied()
            .expect("AllCoresSlider region must exist");
        gui.apply_slider_drag(all_reg.action, all_reg.x, all_reg.x, all_reg.w);
        assert_eq!(gui.staged_all_co, -50);
        assert_eq!(gui.staged_offsets, vec![Some(-50); 8]);

        // Test Save Config button writes atomically to cfg_path
        let eff = gui.handle_click(save_reg.x + 4, save_reg.y + 4);
        assert_eq!(eff, GuiEffect::SavedConfig);
        assert!(!gui.has_staged_edits);
        let reloaded = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(reloaded.all_core_offset, Some(-50));
        assert!(reloaded.core_offsets.is_empty());
        assert!(reloaded.sparse_core_offsets.is_empty());
        assert_eq!(reloaded.tctl_max_c, None);

        // Test ZoomIn button
        let zoom_in_reg = gui
            .regions
            .iter()
            .find(|r| matches!(r.action, UiAction::ZoomIn))
            .copied()
            .expect("ZoomIn button must exist");
        gui.handle_click(zoom_in_reg.x + 2, zoom_in_reg.y + 2);
        assert!((gui.font_zoom - 1.1).abs() < 0.01);

        // Test all 5 tabs in BOTH active mode and inactive/instruction-page mode
        // across 960x640, 1x (1380x860), 2x (2760x1720), and 6K HiDPI (3864x2408)
        // at zoom levels 0.75, 1.0, 1.35, and 1.65 (max zoom)
        for &(w, h) in &[(960, 640), (1380, 860), (2760, 1720), (3864, 2408)] {
            let mut test_fb = Framebuffer::new(w, h);
            for &zoom in &[0.75f32, 1.0, 1.35, 1.65] {
                gui.font_zoom = zoom;
                for &active_sub in &[true, false] {
                    gui.snap.pstate.active = active_sub;
                    gui.snap.smu_adv.active = active_sub;
                    gui.snap.igpu.active = active_sub;
                    gui.show_setup_guide = !active_sub;
                    for tab in [
                        ActiveTab::Dashboard,
                        ActiveTab::LimitsAndPresets,
                        ActiveTab::AmdPstate,
                        ActiveTab::SmuAdvanced,
                        ActiveTab::IgpuDpm,
                    ] {
                        gui.tab = tab;
                        gui.render(&mut test_fb);
                        assert_valid_non_overlapping_regions(&gui.regions, w, h);
                        assert_valid_non_overlapping_text_boxes(
                            &test_fb.text_boxes,
                            &gui.regions,
                            w,
                            h,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_gui_save_preserves_none_and_multi_tab_edits() {
        let root = unique_temp_dir("gui_save_none");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");
        let cfg = crate::config::CpuAdjustConfig::default();
        cfg.save_to_path(&cfg_path).unwrap();

        let mut st = crate::server::DaemonSharedState::new(smu, cfg_path.clone(), cfg);
        let mut snap = st.collect_snapshot(true);
        snap.pstate.active = true;
        snap.smu_adv.active = true;
        snap.igpu.active = true;

        let mut gui = NativeGuiState::from_snapshot_with_paths(
            snap.clone(),
            cfg_path.clone(),
            root.join("sys/devices/system/cpu"),
        );

        // 1. Edit only TctlMax on Limits tab -> seeded from live PM table (95 °C) -> step -4 -> 91 °C
        gui.tab = ActiveTab::LimitsAndPresets;
        let eff = gui.trigger_action(UiAction::StepTctlMax(-4));
        assert_eq!(eff, GuiEffect::None);
        assert_eq!(gui.staged_tctl_max, Some(91));
        assert!(!gui.staged_co_set);

        let eff = gui.commit_staged();
        assert_eq!(eff, GuiEffect::SavedConfig);
        let saved = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(saved.tctl_max_c, Some(91));
        assert_eq!(saved.all_core_offset, None);
        assert!(saved.core_offsets.is_empty());
        assert!(saved.sparse_core_offsets.is_empty());
        assert_eq!(saved.gfx_co_margin, None);
        assert_eq!(saved.pbo_scalar, None);
        assert_eq!(saved.scaling_min_freq_mhz, None);
        assert_eq!(saved.scaling_max_freq_mhz, None);
        assert_eq!(saved.ppt_limit_w, None);
        assert_eq!(saved.tdc_limit_a, None);
        assert_eq!(saved.edc_limit_a, None);

        // 2. Stale daemon snapshot arriving before daemon applies must NOT clobber our just-saved staged value,
        //    and as soon as the daemon reports a different mtime (even older, e.g. cp -p), the guard clears (#29, #30).
        let mut stale_snap = snap.clone();
        stale_snap.config.tctl_max_c = None;
        stale_snap.config_mtime_ms = gui.pre_save_daemon_mtime_ms;
        stale_snap.applied_config_mtime_ms = gui.pre_save_daemon_mtime_ms;
        gui.sync_from_snapshot(stale_snap);
        assert_eq!(gui.staged_tctl_max, Some(91));
        assert_eq!(gui.snap.config.tctl_max_c, Some(91));

        // 3. Stage edits across multiple tabs (Dashboard CO + Limits PPT + P-State MinFreq + SMU Adv GfxCo) and save once
        gui.tab = ActiveTab::Dashboard;
        gui.trigger_action(UiAction::StepAllCores(-10));
        assert!(gui.staged_co_set);
        assert_eq!(gui.staged_offsets, vec![Some(-10); 8]);

        gui.tab = ActiveTab::LimitsAndPresets;
        gui.trigger_action(UiAction::TogglePpt);
        assert_eq!(gui.staged_ppt, Some(142));

        // Verify validator-minimum seeding when live value is 0 (#27)
        gui.trigger_action(UiAction::ToggleTdcSoc);
        assert_eq!(gui.staged_tdc_soc, Some(10));
        gui.trigger_action(UiAction::ToggleTdcSoc);
        assert_eq!(gui.staged_tdc_soc, None);

        gui.tab = ActiveTab::AmdPstate;
        gui.trigger_action(UiAction::ToggleMinFreq);
        assert!(gui.staged_min_freq_mhz.is_some());

        gui.tab = ActiveTab::SmuAdvanced;
        gui.trigger_action(UiAction::StepGfxCo(-5));
        assert_eq!(gui.staged_gfx_co, Some(-5));

        let eff = gui.commit_staged();
        assert_eq!(eff, GuiEffect::SavedConfig);
        let multi = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(multi.tctl_max_c, Some(91));
        assert_eq!(multi.all_core_offset, Some(-10));
        assert!(multi.core_offsets.is_empty());
        assert_eq!(multi.ppt_limit_w, Some(142));
        assert!(multi.scaling_min_freq_mhz.is_some());
        assert_eq!(multi.gfx_co_margin, Some(-5));
        assert_eq!(multi.pbo_scalar, None);
        assert_eq!(multi.scaling_max_freq_mhz, None);

        // 4. Preset merges non-overlapping staged edits on other tabs (#31)
        gui.trigger_action(UiAction::StepGfxCo(-2)); // -5 - 2 = -7 staged on SMU Adv tab
        assert_eq!(gui.trigger_action(UiAction::Preset("daily")), GuiEffect::SavedConfig);
        let after_preset = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(after_preset.gfx_co_margin, Some(-7));
        assert_eq!(after_preset.all_core_offset, Some(-10));
        assert_eq!(after_preset.tctl_max_c, Some(90));
        assert_eq!(after_preset.ppt_limit_w, None);

        // 5. Explicit ToggleCo / ToggleTctlMax / ToggleGfxCo / ToggleMinFreq back to BIOS (None/empty)
        gui.trigger_action(UiAction::ToggleCo);
        gui.trigger_action(UiAction::ToggleTctlMax);
        gui.trigger_action(UiAction::ToggleGfxCo);
        gui.trigger_action(UiAction::ToggleMinFreq);
        assert_eq!(gui.commit_staged(), GuiEffect::SavedConfig);
        let cleared = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert!(!cleared.has_any_co());
        assert_eq!(cleared.tctl_max_c, None);
        assert_eq!(cleared.gfx_co_margin, None);
        assert_eq!(cleared.scaling_min_freq_mhz, None);
        assert_eq!(cleared.ppt_limit_w, None);

        // 6. Damaged config can be replaced via confirm-click on Preset("stock") for ANY load failure:
        //    empty file, invalid UTF-8, oversized > 64 KiB, parse error, or cross-field validation error (#6, #10, #17)
        let damaged_payloads: Vec<Vec<u8>> = vec![
            b"".to_vec(),                                                                 // 0-byte empty file
            vec![0xFF, 0xFE, 0xFD, 0x00],                                                 // invalid UTF-8
            format!("tctl_max_c = 85\n# {}\n", "A".repeat(70 * 1024)).into_bytes(),       // > 64 KiB
            b"not_a_key_value_line\n".to_vec(),                                           // syntax/parse error
            b"scaling_min_freq_mhz = 5000\nscaling_max_freq_mhz = 3000\n".to_vec(),       // cross-field validation error
            b"tctl_max_c = 999\n".to_vec(),                                               // range validation error
        ];
        for payload in damaged_payloads {
            std::fs::write(&cfg_path, &payload).unwrap();
            gui.trigger_action(UiAction::TogglePpt);
            assert_eq!(gui.commit_staged(), GuiEffect::None);
            assert!(
                gui.pending_force_reset,
                "pending_force_reset must be armed for damaged payload len={}",
                payload.len()
            );
            assert_eq!(
                gui.trigger_action(UiAction::Preset("stock")),
                GuiEffect::SavedConfig
            );
            assert!(!gui.pending_force_reset);
            let recovered = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
            assert_eq!(
                recovered,
                crate::config::CpuAdjustConfig::default_for_cpu(&gui.snap.cpu_name)
            );
        }

        // 7. Unsetting an individual core (`ToggleCoreCo`) works whether its value comes from:
        //    (a) sparse `core_N`, (b) dense `core_offsets` (including owner's legacy config), or (c) `all_core_offset` (#7, #11).
        // 7a. From all_core_offset = -25, unset Core 3 -> Core 3 becomes None, cores 0,1,2,4,5,6,7 stay -25
        gui.trigger_action(UiAction::Preset("daily")); // all_core_offset = -10
        gui.trigger_action(UiAction::ToggleCoreCo(3));
        assert_eq!(gui.staged_offsets[3], None);
        assert_eq!(gui.commit_staged(), GuiEffect::SavedConfig);
        let after_unset_all = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(after_unset_all.effective_core_offset(3), None);
        for c in [0, 1, 2, 4, 5, 6, 7] {
            assert_eq!(after_unset_all.effective_core_offset(c), Some(-10));
        }

        // 7b. From owner's legacy dense + duplicate sparse config, unset Core 1 -> Core 1 becomes None, others keep their values
        let legacy_toml = "\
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
        std::fs::write(&cfg_path, legacy_toml).unwrap();
        let legacy_loaded = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        gui.sync_staged_from_config(&legacy_loaded);
        gui.trigger_action(UiAction::ToggleCoreCo(1));
        assert_eq!(gui.staged_offsets[1], None);
        assert_eq!(gui.commit_staged(), GuiEffect::SavedConfig);
        let after_unset_legacy = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(after_unset_legacy.effective_core_offset(1), None);
        assert_eq!(after_unset_legacy.effective_core_offset(0), Some(-17));
        assert_eq!(after_unset_legacy.effective_core_offset(2), Some(-23));
        assert_eq!(after_unset_legacy.effective_core_offset(4), Some(-12));

        // 8. "Reset CO to BIOS" (`ToggleCo`) followed by a single-core edit (`StepCore(0, -10)`)
        //    must result in ONLY Core 0 being set and every other core unset (#9).
        gui.trigger_action(UiAction::Preset("daily")); // all_core_offset = -10
        assert!(gui.staged_co_set);
        gui.trigger_action(UiAction::ToggleCo); // Reset all CO to BIOS
        assert!(!gui.staged_co_set);
        assert!(gui.dirty.co_reset_to_bios);
        gui.trigger_action(UiAction::StepCore(0, -10)); // Edit Core 0 only
        assert!(
            gui.dirty.co_reset_to_bios,
            "co_reset_to_bios must stay true when a single core is edited after Reset CO to BIOS"
        );
        assert_eq!(gui.commit_staged(), GuiEffect::SavedConfig);
        let after_reset_then_edit =
            crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(after_reset_then_edit.all_core_offset, None);
        assert!(after_reset_then_edit.core_offsets.is_empty());
        assert_eq!(after_reset_then_edit.effective_core_offset(0), Some(-10));
        for c in 1..8 {
            assert_eq!(
                after_reset_then_edit.effective_core_offset(c),
                None,
                "core {} must remain unset (None) after Reset CO to BIOS + Core 0 edit",
                c
            );
        }
    }

    #[test]
    fn test_gui_ignores_spoofed_daemon_config_path_and_keeps_sticky_errors() {
        let root = unique_temp_dir("gui_spoof_path");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let local_cfg_path = root.join("local_config.toml");
        let spoofed_path = root.join("spoofed_victim.toml");
        let mut local_cfg = crate::config::CpuAdjustConfig::default();
        local_cfg.ppt_limit_w = Some(105);
        local_cfg.save_to_path(&local_cfg_path).unwrap();

        let mut daemon_cfg = crate::config::CpuAdjustConfig::default();
        daemon_cfg.ppt_limit_w = Some(142);
        let mut st = crate::server::DaemonSharedState::new(
            smu,
            spoofed_path.clone(),
            daemon_cfg,
        );
        let mut snap = st.collect_snapshot(true);
        snap.from_daemon = true;
        snap.config_path = spoofed_path.clone();

        let mut gui = NativeGuiState::from_snapshot_with_paths(
            snap.clone(),
            local_cfg_path.clone(),
            root.join("sys/devices/system/cpu"),
        );
        // Local config_path must NOT be overwritten by snap.config_path, and staged fields
        // must seed from local_cfg_path (105W), not the daemon's config (142W) (#39).
        assert_eq!(gui.config_path, local_cfg_path);
        assert_eq!(gui.staged_ppt, Some(105));
        assert!(gui.status_is_err);
        assert!(gui.status_banner.contains("Warning: daemon watches"));

        // Saving writes to local_cfg_path, never to spoofed_path
        gui.trigger_action(UiAction::StepTctlMax(-1));
        gui.commit_staged();
        assert!(!spoofed_path.exists());
        let saved = crate::config::CpuAdjustConfig::load_from_path(&local_cfg_path).unwrap();
        assert_eq!(saved.tctl_max_c, Some(94));
        assert_eq!(saved.ppt_limit_w, Some(105));

        // Sticky local save error survives sync_from_snapshot (use a directory path so O_RDWR/S_ISREG refuses)
        let dir_as_cfg = root.join("dir_not_a_file");
        std::fs::create_dir_all(&dir_as_cfg).unwrap();
        gui.config_path = dir_as_cfg;
        gui.trigger_action(UiAction::StepTctlMax(-1));
        let eff = gui.commit_staged();
        assert_eq!(eff, GuiEffect::None);
        assert!(gui.status_is_err);
        assert!(gui.sticky_local_error.is_some());

        let mut ok_snap = snap;
        ok_snap.config_path = gui.config_path.clone();
        ok_snap.apply_status = "ok".to_string();
        gui.sync_from_snapshot(ok_snap);
        assert!(gui.status_is_err);
        assert!(
            gui.status_banner.contains("Failed to save config")
                || gui.status_banner.contains("Permission denied"),
            "got: {}",
            gui.status_banner
        );
    }

    #[test]
    fn test_gui_permission_banner_formatting() {
        use crate::config::{config_permission_hint_from, gui_permission_banner_from_hint};

        let root = unique_temp_dir("gui_perm_banner");
        let group_path = root.join("group");
        let passwd_path = root.join("passwd");
        let status_path = root.join("status");
        let cfg_path = root.join("config.toml");

        #[cfg(unix)]
        extern "C" {
            fn getuid() -> u32;
        }
        #[cfg(unix)]
        let test_uid = unsafe { getuid() };
        #[cfg(not(unix))]
        let test_uid = 1000;

        // User is member of cpu-adjust, but session doesn't have gid (Case 3)
        std::fs::write(&group_path, "cpu-adjust:x:998:guiuser\n").unwrap();
        std::fs::write(
            &passwd_path,
            format!(
                "guiuser:x:{}:1000:GUI User:/home/guiuser:/bin/bash\n",
                test_uid
            ),
        )
        .unwrap();
        std::fs::write(
            &status_path,
            "Gid:\t1000\t1000\t1000\t1000\nGroups:\t1000 4 24\n",
        )
        .unwrap();

        let hint = config_permission_hint_from(&cfg_path, &group_path, &passwd_path, &status_path);
        assert!(hint.starts_with("You're in the 'cpu-adjust' group"));

        let banner = gui_permission_banner_from_hint(&hint);
        assert!(banner.starts_with("Log out and back in"));
        assert!(banner.contains("You're in the 'cpu-adjust' group"));
        assert!(banner.contains("sg cpu-adjust -c 'cpu-adjust gui'"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_gui_pstate_inverted_freq_bounds_do_not_panic() {
        let root = unique_temp_dir("gui_inv_freq");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");
        let mut st = crate::server::DaemonSharedState::new(
            smu,
            cfg_path.clone(),
            crate::config::CpuAdjustConfig::default(),
        );
        let mut snap = st.collect_snapshot(true);
        // Simulate unpopulated or inverted sysfs bounds where cpuinfo_min_freq > cpuinfo_max_freq
        snap.pstate.cpuinfo_min_freq_mhz = 6000;
        snap.pstate.cpuinfo_max_freq_mhz = 3000;
        snap.pstate.scaling_min_freq_mhz = 0;
        snap.pstate.scaling_max_freq_mhz = 0;

        let mut gui = NativeGuiState::from_snapshot_with_paths(
            snap,
            cfg_path,
            root.join("sys/devices/system/cpu"),
        );
        gui.apply_slider_drag(UiAction::PstateMinFreqSlider, 50, 0, 100);
        gui.apply_slider_drag(UiAction::PstateMaxFreqSlider, 50, 0, 100);
        assert!(gui.staged_min_freq_mhz.is_some());
        assert!(gui.staged_max_freq_mhz.is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_gui_small_screen_window_geometry_and_rendering_do_not_panic() {
        // Round 4 Fix 5 (finding #8): verify `compute_initial_window_geometry` and full 6-view
        // layout rendering on small screens (800x600, 1024x768, 1280x720, 1366x768, 1440x900, 1600x900).
        let root = unique_temp_dir("gui_small_screens");
        let smu = populate_fake_sysfs(&root, 8, CODENAME_RAPHAEL);
        let cfg_path = root.join("config.toml");
        let mut st = crate::server::DaemonSharedState::new(
            smu,
            cfg_path.clone(),
            crate::config::CpuAdjustConfig::default(),
        );
        let snap = st.collect_snapshot(true);
        let mut gui = NativeGuiState::from_snapshot_with_paths(
            snap,
            cfg_path,
            root.join("sys/devices/system/cpu"),
        );

        let screen_sizes = [
            (800, 600),
            (1024, 768),
            (1280, 720),
            (1366, 768),
            (1440, 900),
            (1600, 900),
            (1280, 1024),
        ];
        let tabs = [
            ActiveTab::Dashboard,
            ActiveTab::LimitsAndPresets,
            ActiveTab::AmdPstate,
            ActiveTab::SmuAdvanced,
            ActiveTab::IgpuDpm,
        ];

        for &(sw, sh) in &screen_sizes {
            for &env_scale in &[None, Some(0.75), Some(1.0), Some(1.5)] {
                let (_scale, init_w, init_h, pos_x, pos_y) =
                    compute_initial_window_geometry(sw, sh, 96.0, env_scale);
                assert!(init_w <= sw as usize && init_h <= sh as usize);
                assert!(pos_x >= 0 && pos_y >= 0);
            }
            let (_, init_w, init_h, _, _) = compute_initial_window_geometry(sw, sh, 96.0, None);
            let mut fb = Framebuffer::new(init_w, init_h);
            for &tab in &tabs {
                gui.tab = tab;
                gui.show_setup_guide = false;
                gui.render(&mut fb);
                assert!(!gui.regions.is_empty());
            }
            gui.show_setup_guide = true;
            gui.render(&mut fb);
        }

        // Round 5 Fix 4 (finding #2) & Fix 1 (finding #1):
        // Verify a 16-core (7950X) and 12-core (7900X) fake render all core cards and controls
        // strictly inside the panel above the bottom status bar across all supported window sizes,
        // with zero overlapping regions or text boxes, and verify `core_live_differs_from_effective`.
        assert!(NativeGuiState::core_live_differs_from_effective(
            Some(-20),
            None
        ));
        assert!(!NativeGuiState::core_live_differs_from_effective(
            Some(0),
            None
        ));
        assert!(NativeGuiState::core_live_differs_from_effective(
            Some(-15),
            Some(-20)
        ));
        assert!(!NativeGuiState::core_live_differs_from_effective(
            Some(-20),
            Some(-20)
        ));

        for &ncores in &[12usize, 16usize] {
            let root_hi = unique_temp_dir(&format!("gui_{}c_layout", ncores));
            let smu_hi = populate_fake_sysfs(&root_hi, ncores, CODENAME_RAPHAEL);
            let cfg_hi = root_hi.join("config.toml");
            let mut st_hi = crate::server::DaemonSharedState::new(
                smu_hi,
                cfg_hi.clone(),
                crate::config::CpuAdjustConfig::default(),
            );
            let snap_hi = st_hi.collect_snapshot(true);
            assert_eq!(snap_hi.cores.len(), ncores);
            let mut gui_hi = NativeGuiState::from_snapshot_with_paths(
                snap_hi,
                cfg_hi,
                root_hi.join("sys/devices/system/cpu"),
            );

            for &(sw, sh) in &screen_sizes {
                let (_, init_w, init_h, _, _) = compute_initial_window_geometry(sw, sh, 96.0, None);
                let mut fb = Framebuffer::new(init_w, init_h);
                let s = NativeGuiState::layout_scale(&fb);
                let bar_y = init_h as i32 - ((38.0 * s).round() as i32);

                gui_hi.tab = ActiveTab::Dashboard;
                gui_hi.show_setup_guide = false;
                gui_hi.render(&mut fb);

                for core_idx in 0..ncores {
                    let slider_reg = gui_hi
                        .regions
                        .iter()
                        .find(|r| matches!(r.action, UiAction::CoreSlider(i) if i == core_idx))
                        .unwrap_or_else(|| {
                            panic!(
                                "missing CoreSlider({}) on {}c dashboard at {}x{}",
                                core_idx, ncores, init_w, init_h
                            )
                        });
                    assert!(
                        slider_reg.y + slider_reg.h <= bar_y,
                        "Core {} slider bottom ({}) overlaps or falls below status bar ({}) on {}c at {}x{}",
                        core_idx,
                        slider_reg.y + slider_reg.h,
                        bar_y,
                        ncores,
                        init_w,
                        init_h
                    );
                }

                assert_valid_non_overlapping_regions(&gui_hi.regions, init_w, init_h);
                assert_valid_non_overlapping_text_boxes(
                    &fb.text_boxes,
                    &gui_hi.regions,
                    init_w,
                    init_h,
                );
            }
        }
    }

    #[test]
    fn test_gui_partially_fused_9900x_auto_resets_stale_7700x_and_guides_all_core_co() {
        use crate::smu::test_support::populate_fake_sysfs_with_ccd_layout;
        use crate::smu::CODENAME_GRANITERIDGE;

        let root = unique_temp_dir("gui_9900x_2x6");
        let smu = populate_fake_sysfs_with_ccd_layout(
            &root,
            &[&[0, 1, 2, 3, 4, 5], &[8, 9, 10, 11, 12, 13]],
            true,
            CODENAME_GRANITERIDGE,
        );
        let cfg_path = root.join("config.toml");

        // Stale legacy 8-core 7700X config still on disk (e.g. before daemon reset persisted)
        let mut stale_7700x = crate::config::CpuAdjustConfig::default();
        stale_7700x.tctl_max_c = Some(87);
        stale_7700x.ppt_limit_w = Some(130);
        stale_7700x.core_offsets = vec![-15, -21, -20, -21, -12, -21, -12, -16];
        stale_7700x.save_to_path(&cfg_path).unwrap();

        let mut st = crate::server::DaemonSharedState::new(
            smu,
            cfg_path.clone(),
            crate::config::CpuAdjustConfig::default(),
        );
        let snap = st.collect_snapshot(true);
        assert_eq!(snap.cores.len(), 12);
        assert_eq!(snap.cpu_name, "AMD Ryzen 9 9900X 12-Core Processor");

        let mut gui = NativeGuiState::from_snapshot_with_paths(
            snap,
            cfg_path.clone(),
            root.join("sys/devices/system/cpu"),
        );
        assert!(!gui.per_core_co_supported());

        // Per-core controls and CPPC Tiered must not stage invalid per-core edits on 6C/CCD
        assert_eq!(gui.trigger_action(UiAction::StepCore(0, -5)), GuiEffect::None);
        assert!(!gui.has_staged_edits);
        assert!(!gui.status_is_err);
        assert!(gui.status_banner.contains("All Cores"), "got: {}", gui.status_banner);

        assert_eq!(
            gui.trigger_action(UiAction::ToggleCoreCo(0)),
            GuiEffect::None
        );
        assert!(!gui.has_staged_edits);

        assert_eq!(
            gui.trigger_action(UiAction::Preset("cppc_tiered")),
            GuiEffect::None
        );
        assert!(gui.status_banner.contains("All Cores"), "got: {}", gui.status_banner);

        let mut fb = Framebuffer::new(BASE_WIN_W, BASE_WIN_H);
        gui.render(&mut fb);
        assert_valid_non_overlapping_regions(&gui.regions, BASE_WIN_W, BASE_WIN_H);

        // Adjusting All-Core CO and saving must auto-reset the stale 7700X config and save cleanly
        assert_eq!(gui.trigger_action(UiAction::StepAllCores(-10)), GuiEffect::None);
        assert!(gui.has_staged_edits);
        assert_eq!(gui.commit_staged(), GuiEffect::SavedConfig);

        let saved = crate::config::CpuAdjustConfig::load_from_path(&cfg_path).unwrap();
        assert_eq!(
            saved.cpu_model.as_deref(),
            Some("AMD Ryzen 9 9900X 12-Core Processor")
        );
        assert_eq!(saved.all_core_offset, Some(-10));
        assert!(saved.core_offsets.is_empty());
        assert!(saved.sparse_core_offsets.is_empty());
        assert_eq!(saved.tctl_max_c, None);
        assert_eq!(saved.ppt_limit_w, None);
    }
}
