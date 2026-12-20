//! Persistent user configuration for Spotlight Pointer.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PointerMode {
    RedDot,
    Magnifier,
}

impl Default for PointerMode {
    fn default() -> Self {
        Self::RedDot
    }
}

impl PointerMode {
    pub fn toggled(self) -> Self {
        match self {
            Self::RedDot => Self::Magnifier,
            Self::Magnifier => Self::RedDot,
        }
    }
}

/// Visual rendering style for the laser pointer dot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DotStyle {
    /// Pure soft fuzzy laser glow (no white border, no hard edge).
    SoftLaser,
    /// Clean crisp solid dot (no white border, no fuzzy halo).
    Solid,
    /// Crisp solid dot with a clean white outline border (no fuzzy halo).
    WhiteBorder,
}

impl Default for DotStyle {
    fn default() -> Self {
        Self::SoftLaser
    }
}

impl DotStyle {
    pub fn label(self) -> &'static str {
        match self {
            Self::SoftLaser => "Fuzzy",
            Self::Solid => "Solid",
            Self::WhiteBorder => "White Border",
        }
    }
}

/// Corner anchor for the always-on-top digital clock overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClockPosition {
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

impl Default for ClockPosition {
    fn default() -> Self {
        Self::TopRight
    }
}

impl ClockPosition {
    pub fn label(self) -> &'static str {
        match self {
            Self::TopRight => "Top Right",
            Self::TopLeft => "Top Left",
            Self::BottomRight => "Bottom Right",
            Self::BottomLeft => "Bottom Left",
        }
    }
}

/// Special sentinel value meaning "put the clock on whichever display the pointer uses".
pub const CLOCK_MONITOR_SAME_AS_POINTER: &str = "__SAME_AS_POINTER__";

/// Special sentinel value meaning "allow pointer & magnifier to travel seamlessly across all displays".
pub const POINTER_TARGET_ALL_DISPLAYS: &str = "__ALL_DISPLAYS__";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Always starts in Laser Pointer (`RedDot`) mode on launch; not persisted across restarts
    /// so you never begin a new talk unexpectedly stuck in Magnifier mode.
    #[serde(skip)]
    pub mode: PointerMode,

    // Laser dot appearance
    pub dot_style: DotStyle,
    pub dot_radius: f32,
    pub dot_color: [u8; 3],

    // Magnifier appearance
    pub magnifier_radius: f32,
    pub magnifier_zoom: f32,

    // Always-on-top digital clock overlay (ON by default on Primary display!)
    pub clock_enabled: bool,
    pub clock_size: f32,
    pub clock_transparent_bg: bool,
    pub clock_color: [u8; 3],
    pub clock_24h: bool,
    pub clock_show_seconds: bool,
    pub clock_position: ClockPosition,
    /// Optional exact screen `(left, top)` set by dragging the clock directly on screen.
    /// Cleared automatically when picking a preset corner or changing Clock Display.
    pub clock_custom_pos: Option<(i32, i32)>,
    /// None = Primary display (default); Some(CLOCK_MONITOR_SAME_AS_POINTER) = pointer display;
    /// Some(name) = specific display.
    pub clock_monitor_name: Option<String>,

    // Pointer motion & behavior
    pub gyro_sensitivity: f32,
    pub clear_on_release: bool,
    pub last_pointer_pos: (f32, f32),
    pub last_virtual_pos: Option<(f32, f32)>,

    /// Pointer display targeting:
    /// - None = Auto (automatically selects external Crestron/Projector when attached, else external/primary)
    /// - Some(POINTER_TARGET_ALL_DISPLAYS) = seamlessly glide across all connected displays
    /// - Some(name) = lock to a specific display
    pub target_monitor_name: Option<String>,

    // Keyboard / mouse fallbacks (for testing without remote)
    pub allow_middle_mouse_fallback: bool,
    pub allow_f9_fallback: bool,

    /// Optional Wayland xdg-desktop-portal ScreenCast restore token (Linux only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wayland_screencast_token: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            mode: PointerMode::RedDot,
            dot_style: DotStyle::SoftLaser,
            dot_radius: 18.0,
            dot_color: [245, 24, 24],
            magnifier_radius: 120.0,
            magnifier_zoom: 2.0,
            clock_enabled: true,
            clock_size: 36.0,
            clock_transparent_bg: false,
            clock_color: [248, 250, 255],
            clock_24h: false,
            clock_show_seconds: false,
            clock_position: ClockPosition::TopRight,
            clock_custom_pos: None,
            clock_monitor_name: None,
            gyro_sensitivity: 1.0,
            clear_on_release: true,
            last_pointer_pos: (0.5, 0.5),
            last_virtual_pos: None,
            target_monitor_name: None,
            allow_middle_mouse_fallback: true,
            allow_f9_fallback: true,
            wayland_screencast_token: None,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> Option<PathBuf> {
        #[cfg(windows)]
        {
            std::env::var_os("APPDATA").map(|dir| {
                PathBuf::from(dir)
                    .join("SpotlightPointer")
                    .join("config.json")
            })
        }
        #[cfg(not(windows))]
        {
            if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
                Some(
                    PathBuf::from(xdg)
                        .join("spotlight-pointer")
                        .join("config.json"),
                )
            } else {
                std::env::var_os("HOME").map(|home| {
                    PathBuf::from(home)
                        .join(".config")
                        .join("spotlight-pointer")
                        .join("config.json")
                })
            }
        }
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let mut cfg: Self = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        };
        cfg.mode = PointerMode::RedDot;
        cfg
    }

    /// Atomic save via temporary sibling file so config.json can never be partially
    /// written or corrupted by concurrent exit/timer saves.
    pub fn save(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            // On Windows, rename fails if target exists; remove-then-rename or replace safely.
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&path);
                if std::fs::rename(&tmp, &path).is_err() {
                    let _ = std::fs::write(&path, &json);
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
    }
}

/// Format current local wall-clock time cleanly with zero external crates.
pub fn format_local_time(use_24h: bool, show_seconds: bool) -> String {
    let (hour, min, sec) = current_local_hms();
    if use_24h {
        if show_seconds {
            format!("{:02}:{:02}:{:02}", hour, min, sec)
        } else {
            format!("{:02}:{:02}", hour, min)
        }
    } else {
        let ampm = if hour >= 12 { "PM" } else { "AM" };
        let h12 = match hour % 12 {
            0 => 12,
            h => h,
        };
        if show_seconds {
            format!("{}:{:02}:{:02} {}", h12, min, sec, ampm)
        } else {
            format!("{}:{:02} {}", h12, min, ampm)
        }
    }
}

#[cfg(windows)]
fn current_local_hms() -> (u16, u16, u16) {
    use std::mem::zeroed;
    use winapi::um::minwinbase::SYSTEMTIME;
    use winapi::um::sysinfoapi::GetLocalTime;
    unsafe {
        let mut st: SYSTEMTIME = zeroed();
        GetLocalTime(&mut st);
        (st.wHour, st.wMinute, st.wSecond)
    }
}

#[cfg(target_os = "linux")]
fn current_local_hms() -> (u16, u16, u16) {
    use std::mem::zeroed;
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = zeroed();
        libc::localtime_r(&now, &mut tm);
        (
            tm.tm_hour.clamp(0, 23) as u16,
            tm.tm_min.clamp(0, 59) as u16,
            tm.tm_sec.clamp(0, 59) as u16,
        )
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn current_local_hms() -> (u16, u16, u16) {
    (12, 0, 0)
}
