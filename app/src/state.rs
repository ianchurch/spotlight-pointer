//! Shared real-time pointer, display-routing, and overlay state.

use crate::config::{
    AppConfig, PointerMode, CLOCK_MONITOR_SAME_AS_POINTER, POINTER_TARGET_ALL_DISPLAYS,
};
use crate::hidpp::{ConnectedRemote, RemoteEvent};
use crate::platform::{self, MonitorRect};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Score a display for `Auto (Projector)` selection.
/// Higher score wins:
///   110 — External Crestron AV / lecture-hall projector
///   100 — External display with "projector" in its EDID name
///    85 — External known projector / AV switcher brand (Epson, Panasonic, Extron, BenQ, etc.)
///    55 — External non-TV display
///    35 — External TV (if no projector is attached)
///     0 — Built-in / primary laptop display (fallback when no externals are attached)
pub fn score_projector_candidate(m: &MonitorRect) -> i32 {
    if m.is_internal && m.is_primary {
        return 0;
    }
    let name_l = format!("{} {}", m.friendly_name, m.name).to_ascii_lowercase();

    if !m.is_internal {
        if name_l.contains("crestron") {
            return 110;
        }
        if name_l.contains("projector") {
            return 100;
        }
        const PROJECTOR_KEYWORDS: &[&str] = &[
            "epson",
            "panasonic",
            "optoma",
            "benq",
            "christie",
            "barco",
            "infocus",
            "hitachi",
            "nec",
            "sony vpl",
            "extron",
            "amx",
            "kramer",
            "viewsonic",
            "sharp",
            "casio",
            "vivitek",
            "ricoh",
        ];
        if PROJECTOR_KEYWORDS.iter().any(|k| name_l.contains(k)) {
            return 85;
        }
        const TV_KEYWORDS: &[&str] = &[
            " tv",
            "tv ",
            "lgtv",
            "lg tv",
            "samsung",
            "bravia",
            "vizio",
            "roku",
            "hisense",
            "tcl",
            "firetv",
            "oled",
            "qled",
            "sony tv",
        ];
        let is_tv = TV_KEYWORDS.iter().any(|k| name_l.contains(k))
            || name_l.trim().ends_with("tv");
        let non_primary_bonus = if !m.is_primary { 5 } else { 0 };
        if is_tv {
            return 30 + non_primary_bonus;
        }
        return 50 + non_primary_bonus;
    }

    if !m.is_primary {
        20
    } else {
        0
    }
}

/// Automatically select the best projector / external presentation display.
pub fn choose_auto_projector(monitors: &[MonitorRect]) -> MonitorRect {
    if monitors.is_empty() {
        return MonitorRect::default();
    }
    monitors
        .iter()
        .max_by_key(|m| score_projector_candidate(m))
        .cloned()
        .unwrap_or_else(|| monitors[0].clone())
}

/// Project `(x, y)` onto the nearest point inside the union of all connected displays
/// so L-shaped or mismatched-height monitor setups never create dead zones.
pub fn clamp_to_monitors(monitors: &[MonitorRect], x: f32, y: f32) -> (f32, f32) {
    if monitors.is_empty() {
        return (x, y);
    }
    for m in monitors {
        let min_x = (m.left + 4) as f32;
        let max_x = (m.right() - 4).max(m.left + 4) as f32;
        let min_y = (m.top + 4) as f32;
        let max_y = (m.bottom() - 4).max(m.top + 4) as f32;
        if x >= min_x && x <= max_x && y >= min_y && y <= max_y {
            return (x, y);
        }
    }
    let mut best = (x, y);
    let mut best_d2 = f32::INFINITY;
    for m in monitors {
        let min_x = (m.left + 4) as f32;
        let max_x = (m.right() - 4).max(m.left + 4) as f32;
        let min_y = (m.top + 4) as f32;
        let max_y = (m.bottom() - 4).max(m.top + 4) as f32;
        let cx = x.clamp(min_x, max_x);
        let cy = y.clamp(min_y, max_y);
        let d2 = (cx - x) * (cx - x) + (cy - y) * (cy - y);
        if d2 < best_d2 {
            best_d2 = d2;
            best = (cx, cy);
        }
    }
    best
}

pub fn resolve_pointer_monitor(
    monitors: &[MonitorRect],
    target_monitor_name: Option<&str>,
) -> MonitorRect {
    match target_monitor_name {
        None | Some(POINTER_TARGET_ALL_DISPLAYS) => choose_auto_projector(monitors),
        Some(wanted) => monitors
            .iter()
            .find(|m| m.name == wanted)
            .cloned()
            .unwrap_or_else(|| choose_auto_projector(monitors)),
    }
}

pub fn resolve_clock_monitor(
    monitors: &[MonitorRect],
    active_monitor: &MonitorRect,
    clock_monitor_name: Option<&str>,
) -> MonitorRect {
    let primary = || {
        monitors
            .iter()
            .find(|m| m.is_primary)
            .cloned()
            .unwrap_or_else(|| monitors[0].clone())
    };
    match clock_monitor_name {
        None => primary(),
        Some(CLOCK_MONITOR_SAME_AS_POINTER) => active_monitor.clone(),
        Some(wanted) => monitors
            .iter()
            .find(|m| m.name == wanted)
            .cloned()
            .unwrap_or_else(primary),
    }
}

pub struct LiveState {
    pub config: AppConfig,
    pub config_dirty: bool,
    /// Normalized `(0..1, 0..1)` position on `active_monitor` for single-display modes.
    pub pointer_pos: (f32, f32),
    /// Global physical pixel position across all monitors when in `All Displays` mode.
    pub virtual_pos: (f32, f32),
    pub remote_held: bool,
    pub fallback_held: bool,
    pub preview_until: Option<(PointerMode, Instant)>,
    pub monitors: Vec<MonitorRect>,
    pub active_monitor: MonitorRect,
    pub clock_monitor: MonitorRect,
    pub remote: Option<ConnectedRemote>,
    pub status_note: Option<String>,
    pub last_raw_event: Option<String>,
    /// Timestamp of the most recent HID++ button/gyro event (used to filter stray
    /// Mouse Raw Input packets emitted right at button release).
    pub last_hidpp_input_at: Option<Instant>,
    pub toggle_settings_requested: bool,
    pub show_settings_requested: bool,
    pub close_settings_requested: bool,
    pub quit_requested: bool,
}

impl LiveState {
    pub fn new(config: AppConfig, monitors: Vec<MonitorRect>) -> Self {
        let active_monitor =
            resolve_pointer_monitor(&monitors, config.target_monitor_name.as_deref());
        let clock_monitor = resolve_clock_monitor(
            &monitors,
            &active_monitor,
            config.clock_monitor_name.as_deref(),
        );
        let pointer_pos = (
            config.last_pointer_pos.0.clamp(0.02, 0.98),
            config.last_pointer_pos.1.clamp(0.02, 0.98),
        );
        let default_vpos = (
            active_monitor.left as f32 + pointer_pos.0 * active_monitor.width as f32,
            active_monitor.top as f32 + pointer_pos.1 * active_monitor.height as f32,
        );
        let virtual_pos = config
            .last_virtual_pos
            .map(|(vx, vy)| clamp_to_monitors(&monitors, vx, vy))
            .unwrap_or(default_vpos);

        Self {
            config,
            config_dirty: false,
            pointer_pos,
            virtual_pos,
            remote_held: false,
            fallback_held: false,
            preview_until: None,
            monitors,
            active_monitor,
            clock_monitor,
            remote: None,
            status_note: None,
            last_raw_event: None,
            last_hidpp_input_at: None,
            toggle_settings_requested: false,
            show_settings_requested: false,
            close_settings_requested: false,
            quit_requested: false,
        }
    }

    pub fn is_all_displays_mode(&self) -> bool {
        self.config.target_monitor_name.as_deref() == Some(POINTER_TARGET_ALL_DISPLAYS)
    }

    pub fn refresh_monitors(&mut self) {
        self.monitors = platform::enumerate_monitors();
        let prev_active = self.active_monitor.name.clone();
        self.active_monitor =
            resolve_pointer_monitor(&self.monitors, self.config.target_monitor_name.as_deref());
        self.clock_monitor = resolve_clock_monitor(
            &self.monitors,
            &self.active_monitor,
            self.config.clock_monitor_name.as_deref(),
        );
        if self.active_monitor.name != prev_active && self.is_all_displays_mode() {
            // Re-clamp virtual position onto currently attached displays
            self.virtual_pos = clamp_to_monitors(&self.monitors, self.virtual_pos.0, self.virtual_pos.1);
        } else {
            self.virtual_pos = clamp_to_monitors(&self.monitors, self.virtual_pos.0, self.virtual_pos.1);
        }
    }

    /// Re-center pointer on the best active display (projector if attached, else primary).
    pub fn recenter_pointer(&mut self) {
        self.pointer_pos = (0.5, 0.5);
        self.virtual_pos = (
            self.active_monitor.left as f32 + self.active_monitor.width as f32 * 0.5,
            self.active_monitor.top as f32 + self.active_monitor.height as f32 * 0.5,
        );
        self.persist_pointer_position();
    }

    pub fn persist_pointer_position(&mut self) {
        self.config.last_pointer_pos = self.pointer_pos;
        self.config.last_virtual_pos = Some(self.virtual_pos);
        self.config_dirty = true;
    }

    pub fn set_virtual_pos(&mut self, x: f32, y: f32) {
        self.virtual_pos = clamp_to_monitors(&self.monitors, x, y);
        // Keep active_monitor synced to whichever monitor the virtual pointer is currently over
        let (ix, iy) = (self.virtual_pos.0.round() as i32, self.virtual_pos.1.round() as i32);
        if let Some(m) = self.monitors.iter().find(|m| m.contains(ix, iy)) {
            self.pointer_pos = (
                ((self.virtual_pos.0 - m.left as f32) / m.width.max(1) as f32).clamp(0.01, 0.99),
                ((self.virtual_pos.1 - m.top as f32) / m.height.max(1) as f32).clamp(0.01, 0.99),
            );
        }
    }

    /// Returns `(screen_x_px, screen_y_px, monitor_under_pointer, is_all_displays)`.
    pub fn resolve_overlay_screen_pos(&self) -> (i32, i32, MonitorRect, bool) {
        if self.is_all_displays_mode() {
            let cx = self.virtual_pos.0.round() as i32;
            let cy = self.virtual_pos.1.round() as i32;
            let mon = self
                .monitors
                .iter()
                .find(|m| m.contains(cx, cy))
                .cloned()
                .unwrap_or_else(|| self.active_monitor.clone());
            (cx, cy, mon, true)
        } else {
            let cx = self.active_monitor.left
                + (self.pointer_pos.0 * self.active_monitor.width as f32).round() as i32;
            let cy = self.active_monitor.top
                + (self.pointer_pos.1 * self.active_monitor.height as f32).round() as i32;
            (cx, cy, self.active_monitor.clone(), false)
        }
    }

    pub fn active_overlay_mode(&mut self) -> Option<PointerMode> {
        if let Some((mode, until)) = self.preview_until {
            if Instant::now() < until {
                return Some(mode);
            } else {
                self.preview_until = None;
            }
        }
        let held = self.remote_held || self.fallback_held;
        if held || !self.config.clear_on_release {
            Some(self.config.mode)
        } else {
            None
        }
    }

    pub fn toggle_mode(&mut self) {
        self.config.mode = self.config.mode.toggled();
        self.config_dirty = true;
        self.preview_until = Some((
            self.config.mode,
            Instant::now() + Duration::from_millis(650),
        ));
        self.status_note = Some(match self.config.mode {
            PointerMode::RedDot => "Switched to Laser Pointer".to_string(),
            PointerMode::Magnifier => {
                format!("Switched to Magnifier ({:.1}x)", self.config.magnifier_zoom)
            }
        });
    }

    pub fn apply_gyro_delta(&mut self, dx: i16, dy: i16) {
        // Windows physical resolutions (e.g. 2880x1920 HiDPI) use 1.45; Linux Wayland/X11
        // logical coordinates (e.g. 1920x1080) use a calmer 0.88 for equivalent screen feel.
        #[cfg(target_os = "linux")]
        let base_mult = 0.88_f32;
        #[cfg(not(target_os = "linux"))]
        let base_mult = 1.45_f32;
        let scale = self.config.gyro_sensitivity.clamp(0.15, 4.0) * base_mult;
        if self.is_all_displays_mode() {
            let nx = self.virtual_pos.0 + dx as f32 * scale;
            let ny = self.virtual_pos.1 + dy as f32 * scale;
            self.set_virtual_pos(nx, ny);
        } else {
            let mon_w = self.active_monitor.width.max(640) as f32;
            let mon_h = self.active_monitor.height.max(480) as f32;
            let nx = (self.pointer_pos.0 + (dx as f32 * scale) / mon_w).clamp(0.01, 0.99);
            let ny = (self.pointer_pos.1 + (dy as f32 * scale) / mon_h).clamp(0.01, 0.99);
            self.pointer_pos = (nx, ny);
            self.virtual_pos = (
                self.active_monitor.left as f32 + nx * mon_w,
                self.active_monitor.top as f32 + ny * mon_h,
            );
        }
    }

    pub fn apply_remote_event(&mut self, ev: RemoteEvent) {
        match ev {
            RemoteEvent::Connected(info) => {
                self.remote = Some(info);
                self.status_note = Some("Spotlight ready (mouse isolated)".to_string());
            }
            RemoteEvent::Disconnected => {
                self.remote = None;
                self.remote_held = false;
                self.status_note = Some("Remote disconnected — waiting for reconnect".to_string());
            }
            RemoteEvent::BatteryUpdated { percent, charging } => {
                if let Some(r) = self.remote.as_mut() {
                    r.battery_percent = Some(percent);
                    r.charging = charging;
                }
            }
            RemoteEvent::PointerPressed => {
                self.preview_until = None;
                self.remote_held = true;
                self.last_hidpp_input_at = Some(Instant::now());
                self.last_raw_event = Some("Top button pressed".to_string());
            }
            RemoteEvent::PointerReleased => {
                self.remote_held = false;
                self.last_hidpp_input_at = Some(Instant::now());
                self.persist_pointer_position();
                self.last_raw_event = Some("Top button released (position saved)".to_string());
            }
            RemoteEvent::GyroDelta { dx, dy } => {
                self.apply_gyro_delta(dx, dy);
                self.last_hidpp_input_at = Some(Instant::now());
                self.last_raw_event = Some(format!("Gyro delta ({}, {})", dx, dy));
            }
            RemoteEvent::ToggleMode => {
                self.toggle_mode();
                self.last_hidpp_input_at = Some(Instant::now());
                self.last_raw_event = Some("Double-press -> switched mode".to_string());
            }
            RemoteEvent::StatusNote(note) => {
                self.status_note = Some(note);
            }
        }
    }
}

pub struct SharedApp {
    pub state: Mutex<LiveState>,
    pub egui_ctx: Mutex<Option<egui::Context>>,
    pub stop_requested: Arc<AtomicBool>,
    pub resync_requested: Arc<AtomicBool>,
    pub force_reconnect_requested: Arc<AtomicBool>,
    /// True while the Settings GUI window (`eframe`) is currently open.
    pub settings_open: AtomicBool,
    /// Wakes the Windows main thread from zero-CPU sleep to open Settings or quit.
    pub ui_wake: (Mutex<bool>, Condvar),
    /// Wakes the HID++ worker thread immediately out of offline backoff sleep.
    pub hid_wake: Arc<(Mutex<bool>, Condvar)>,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub overlay_wake_hwnd: std::sync::atomic::AtomicIsize,
    #[cfg(target_os = "linux")]
    pub linux_overlay_ready: AtomicBool,
    #[cfg(target_os = "linux")]
    pub linux_clock_ready: AtomicBool,
    #[cfg(target_os = "linux")]
    pub linux_overlay_wake: (Mutex<bool>, Condvar),
}

impl SharedApp {
    pub fn new(config: AppConfig, monitors: Vec<MonitorRect>) -> Self {
        Self {
            state: Mutex::new(LiveState::new(config, monitors)),
            egui_ctx: Mutex::new(None),
            stop_requested: Arc::new(AtomicBool::new(false)),
            resync_requested: Arc::new(AtomicBool::new(false)),
            force_reconnect_requested: Arc::new(AtomicBool::new(false)),
            settings_open: AtomicBool::new(false),
            ui_wake: (Mutex::new(false), Condvar::new()),
            hid_wake: Arc::new((Mutex::new(false), Condvar::new())),
            overlay_wake_hwnd: std::sync::atomic::AtomicIsize::new(0),
            #[cfg(target_os = "linux")]
            linux_overlay_ready: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            linux_clock_ready: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            linux_overlay_wake: (Mutex::new(false), Condvar::new()),
        }
    }

    pub fn set_egui_ctx(&self, ctx: egui::Context) {
        if let Ok(mut g) = self.egui_ctx.lock() {
            *g = Some(ctx);
        }
    }

    pub fn clear_egui_ctx(&self) {
        if let Ok(mut g) = self.egui_ctx.lock() {
            *g = None;
        }
    }

    pub fn wake_main_ui(&self) {
        if let Ok(mut flag) = self.ui_wake.0.lock() {
            *flag = true;
            self.ui_wake.1.notify_all();
        }
    }

    pub fn wake_hid_worker(&self) {
        if let Ok(mut flag) = self.hid_wake.0.lock() {
            *flag = true;
            self.hid_wake.1.notify_all();
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn request_resync(&self) {
        self.resync_requested.store(true, Ordering::Release);
        self.wake_hid_worker();
    }

    pub fn request_force_reconnect(&self) {
        self.force_reconnect_requested.store(true, Ordering::Release);
        self.wake_hid_worker();
    }

    #[cfg(target_os = "linux")]
    pub fn has_native_linux_overlay(&self) -> bool {
        self.linux_overlay_ready.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub fn has_native_linux_clock(&self) -> bool {
        self.linux_clock_ready.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    pub fn wake_linux_overlay(&self) {
        if let Ok(mut flag) = self.linux_overlay_wake.0.lock() {
            *flag = true;
            self.linux_overlay_wake.1.notify_all();
        }
    }

    pub fn notify_ui(&self) {
        // Only request an egui repaint when the Settings window is actually open!
        // Calling request_repaint() on a hidden eframe/winit window on Windows triggers
        // eframe's ControlFlow::Poll busy-spin bug (~90% CPU).
        if self.settings_open.load(Ordering::Acquire) {
            if let Ok(g) = self.egui_ctx.lock() {
                if let Some(ctx) = g.as_ref() {
                    ctx.request_repaint();
                }
            }
        }
        #[cfg(windows)]
        {
            let hwnd = self.overlay_wake_hwnd.load(Ordering::Acquire);
            if hwnd != 0 {
                crate::platform::post_overlay_sync(hwnd);
            }
        }
        #[cfg(target_os = "linux")]
        {
            self.wake_linux_overlay();
        }
    }
}
