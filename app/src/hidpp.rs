//! Cross-platform Logitech Spotlight HID++ 2.0 driver (Bluetooth LE & USB).
//!
//! Uses `hidapi` to talk directly to the Spotlight's vendor HID++ 2.0 channel
//! (`UsagePage 0xFF43 / 0xFF00`) on both Windows and Linux (Ubuntu).
//!
//! By diverting `0x00D8` (Top Pointer Button) with `divert=1, rawXY=1` in
//! feature `0x1B04` (Reprogrammable Controls v4), the Spotlight firmware itself
//! stops moving the OS mouse cursor and instead streams exact button press /
//! release events and raw 16-bit `(dx, dy)` gyro deltas directly to this app.
//! Meanwhile, Next (`0x00D9`) and Back (`0x00DB`) remain native HID keyboard
//! arrow keys so slide control works reliably everywhere.

use hidapi::{HidApi, HidDevice};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub const LOGITECH_VID: u16 = 0x046D;

pub const KNOWN_PIDS: &[(u16, &str, bool)] = &[
    // (PID, Friendly Name, is_bluetooth)
    (0xB503, "Logitech Spotlight", true),
    (0xB504, "Logitech Spotlight Plus", true),
    (0xB505, "Logitech R500s Presenter", true),
    (0xC53E, "Logitech Spotlight", false),
    (0xC53F, "Logitech R500 Presenter", false),
    (0xC52E, "Logitech Presenter", false),
    (0xC538, "Logitech Wireless Presenter", false),
];

// Standard HID++ 2.0 feature IDs
const FEAT_ROOT: u16 = 0x0000;
const FEAT_FEATURE_SET: u16 = 0x0001;
const FEAT_BATTERY_STATUS: u16 = 0x1000;
const FEAT_UNIFIED_BATTERY: u16 = 0x1004;
const FEAT_REPROG_CONTROLS_V4: u16 = 0x1B04;
const FEAT_WIRELESS_DEVICE_STATUS: u16 = 0x1D4B;

// Logitech Spotlight control IDs (CIDs) in feature 0x1B04
pub const CID_LEFT_CLICK: u16 = 0x0050;
pub const CID_POINTER_HOLD: u16 = 0x00D8;
#[allow(dead_code)]
pub const CID_NEXT_SHORT: u16 = 0x00D9;
#[allow(dead_code)]
pub const CID_NEXT_LONG: u16 = 0x00DA;
#[allow(dead_code)]
pub const CID_BACK_SHORT: u16 = 0x00DB;
#[allow(dead_code)]
pub const CID_BACK_LONG: u16 = 0x00DC;
pub const CID_TOP_DOUBLE_TAP: u16 = 0x00DF;

const REPORT_ID_SHORT: u8 = 0x10;
const REPORT_ID_LONG: u8 = 0x11;
const REPORT_LEN_LONG: usize = 20;
const SW_ID: u8 = 0x0A;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedRemote {
    pub label: String,
    pub transport: &'static str,
    pub vid_pid: String,
    pub protocol_version: String,
    pub battery_percent: Option<u8>,
    pub charging: bool,
    pub diverted_ok: bool,
}

#[derive(Clone, Debug)]
pub enum RemoteEvent {
    Connected(ConnectedRemote),
    Disconnected,
    BatteryUpdated { percent: u8, charging: bool },
    PointerPressed,
    PointerReleased,
    GyroDelta { dx: i16, dy: i16 },
    ToggleMode,
    StatusNote(String),
}

#[derive(Clone, Debug)]
pub struct ControlInfo {
    pub cid: u16,
    pub tid: u16,
    pub flags: u8,
    pub flags2: u8,
}

impl ControlInfo {
    pub fn is_divertable(&self) -> bool {
        (self.flags & 0x20) != 0
    }
    pub fn supports_raw_xy(&self) -> bool {
        (self.flags2 & 0x01) != 0
    }
}

struct ActiveSession {
    device: HidDevice,
    short_device: Option<HidDevice>,
    dev_idx: u8,
    reprog_idx: Option<u8>,
    wireless_idx: Option<u8>,
    battery_idx: Option<u8>,
    unified_battery_idx: Option<u8>,
    diverted_cids: Vec<u16>,
    info: ConnectedRemote,
}

impl ActiveSession {
    fn request(
        &self,
        feat_idx: u8,
        func: u8,
        payload: &[u8],
        timeout_ms: i32,
    ) -> Option<[u8; REPORT_LEN_LONG]> {
        hidpp_request(&self.device, self.dev_idx, feat_idx, func, payload, timeout_ms)
    }

    fn apply_diversion(&mut self, verbose: bool) -> bool {
        let Some(reprog_idx) = self.reprog_idx else {
            return false;
        };

        let mut ok_pointer = false;
        self.diverted_cids.clear();

        // Query controls so we only divert CIDs this hardware actually advertises.
        // If BLE is momentarily slow on wake and `query_controls` returns empty,
        // fall back to diverting the standard Spotlight CIDs directly.
        let controls = query_controls(&self.device, self.dev_idx, reprog_idx);
        if verbose {
            println!("  0x1B04 controls ({}):", controls.len());
            for c in &controls {
                println!(
                    "    cid=0x{:04X} tid=0x{:04X} divertable={} rawXY={}",
                    c.cid,
                    c.tid,
                    c.is_divertable(),
                    c.supports_raw_xy()
                );
            }
        }

        // 1) Top pointer hold (0x00D8): divert + rawXY (flags = 0x33)
        //    This stops the Spotlight from moving the OS mouse cursor and routes
        //    exact press/release + raw (dx, dy) gyro deltas to us.
        let want_pointer = controls
            .iter()
            .find(|c| c.cid == CID_POINTER_HOLD)
            .map(|c| if c.supports_raw_xy() { 0x33 } else { 0x03 })
            .or_else(|| if controls.is_empty() { Some(0x33) } else { None });
        if let Some(flags) = want_pointer {
            if set_cid_reporting(&self.device, self.dev_idx, reprog_idx, CID_POINTER_HOLD, flags) {
                self.diverted_cids.push(CID_POINTER_HOLD);
                ok_pointer = true;
            }
        }

        // 2) Top double-tap gesture (0x00DF): divert (flags = 0x03)
        if controls.is_empty()
            || controls
                .iter()
                .any(|c| c.cid == CID_TOP_DOUBLE_TAP && c.is_divertable())
        {
            if set_cid_reporting(&self.device, self.dev_idx, reprog_idx, CID_TOP_DOUBLE_TAP, 0x03) {
                self.diverted_cids.push(CID_TOP_DOUBLE_TAP);
            }
        }

        // 3) Top short-click (0x0050): divert (flags = 0x03) so double-pressing
        //    the top button never sends an accidental Left-Click to PowerPoint
        //    (which would advance the slide!).
        if controls.is_empty()
            || controls
                .iter()
                .any(|c| c.cid == CID_LEFT_CLICK && c.is_divertable())
        {
            if set_cid_reporting(&self.device, self.dev_idx, reprog_idx, CID_LEFT_CLICK, 0x03) {
                self.diverted_cids.push(CID_LEFT_CLICK);
            }
        }

        // Note: Next (0x00D9) and Back (0x00DB) are intentionally left UNDIVERTED
        // so the Spotlight hardware emits standard Right/Left Arrow keys natively.

        self.info.diverted_ok = ok_pointer;
        ok_pointer
    }

    /// Quickly check if `0x00D8` still has `divert=1, rawXY=1` (0x11); if the
    /// remote woke from BLE sleep and lost volatile settings, re-apply immediately.
    fn ensure_diversion_active(&mut self) -> bool {
        let Some(reprog_idx) = self.reprog_idx else {
            return false;
        };
        let payload = [(CID_POINTER_HOLD >> 8) as u8, (CID_POINTER_HOLD & 0xFF) as u8];
        if let Some(resp) = self.request(reprog_idx, 0x02, &payload, 800) {
            let flags = resp[6];
            if (flags & 0x11) == 0x11 {
                return true;
            }
            crate::diag::log(&format!(
                "HID++ 0x00D8 flags drifted to 0x{:02X} — re-applying diversion",
                flags
            ));
            return self.apply_diversion(false);
        }
        crate::diag::log("HID++ ensure_diversion_active timed out");
        false
    }

    fn restore_defaults(&self) {
        let Some(reprog_idx) = self.reprog_idx else {
            return;
        };
        for &cid in &self.diverted_cids {
            // dvalid=1, divert=0, rvalid=1, rawXY=0 -> flags = 0x22
            let _ = set_cid_reporting(&self.device, self.dev_idx, reprog_idx, cid, 0x22);
        }
    }

    /// Lightweight link ping to detect if Bluetooth dropped silently mid-hold.
    fn ping(&self) -> bool {
        self.request(0x00, 0x01, &[0x00, 0x00, 0x5A], 350)
            .map(|r| r[6] == 0x5A)
            .unwrap_or(false)
    }

    fn query_battery(&mut self) -> Option<(u8, bool)> {
        if let Some(idx) = self.battery_idx {
            if let Some(resp) = self.request(idx, 0x00, &[], 500) {
                let pct = resp[4];
                let status = resp[6];
                let charging = matches!(status, 1 | 2 | 3);
                self.info.battery_percent = Some(pct);
                self.info.charging = charging;
                return Some((pct, charging));
            }
        }
        if let Some(idx) = self.unified_battery_idx {
            if let Some(resp) = self.request(idx, 0x01, &[], 500) {
                let pct = resp[4];
                let status = resp[6];
                let charging = matches!(status, 1 | 2 | 3);
                self.info.battery_percent = Some(pct);
                self.info.charging = charging;
                return Some((pct, charging));
            }
        }
        None
    }
}

fn hidpp_request(
    device: &HidDevice,
    dev_idx: u8,
    feat_idx: u8,
    func: u8,
    payload: &[u8],
    timeout_ms: i32,
) -> Option<[u8; REPORT_LEN_LONG]> {
    let mut req = [0u8; REPORT_LEN_LONG];
    req[0] = REPORT_ID_LONG;
    req[1] = dev_idx;
    req[2] = feat_idx;
    req[3] = ((func & 0x0F) << 4) | (SW_ID & 0x0F);
    let n = payload.len().min(REPORT_LEN_LONG - 4);
    req[4..4 + n].copy_from_slice(&payload[..n]);

    if device.write(&req).is_err() {
        return None;
    }

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(50) as u64);
    let mut buf = [0u8; 64];
    while Instant::now() < deadline {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(20, 250) as i32;
        match device.read_timeout(&mut buf, rem) {
            Ok(len) if len >= 7 => {
                // Direct BLE Spotlight (dev_idx == 0xFF) replies with either 0xFF or 0x01 in buf[1].
                let idx_match = dev_idx == 0xFF || buf[1] == dev_idx;
                if (buf[0] == REPORT_ID_LONG || buf[0] == REPORT_ID_SHORT) && idx_match {
                    // Normal reply
                    if buf[2] == feat_idx && (buf[3] & 0x0F) == SW_ID {
                        let mut out = [0u8; REPORT_LEN_LONG];
                        let copy_len = len.min(REPORT_LEN_LONG);
                        out[..copy_len].copy_from_slice(&buf[..copy_len]);
                        return Some(out);
                    }
                    // HID++ 2.0 error reply (0xFF)
                    if buf[2] == 0xFF && buf[3] == feat_idx && (buf[4] & 0x0F) == SW_ID {
                        return None;
                    }
                }
            }
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    None
}

fn get_feature_index(device: &HidDevice, dev_idx: u8, feature_id: u16) -> Option<u8> {
    let payload = [(feature_id >> 8) as u8, (feature_id & 0xFF) as u8];
    let resp = hidpp_request(device, dev_idx, 0x00, 0x00, &payload, 1000)?;
    if resp[4] == 0 {
        None
    } else {
        Some(resp[4])
    }
}

fn query_controls(device: &HidDevice, dev_idx: u8, reprog_idx: u8) -> Vec<ControlInfo> {
    let mut out = Vec::new();
    let Some(cnt_resp) = hidpp_request(device, dev_idx, reprog_idx, 0x00, &[], 1200) else {
        return out;
    };
    let count = cnt_resp[4] as usize;
    for i in 0..count.min(32) {
        if let Some(ci) = hidpp_request(device, dev_idx, reprog_idx, 0x01, &[i as u8], 1200) {
            let cid = u16::from_be_bytes([ci[4], ci[5]]);
            let tid = u16::from_be_bytes([ci[6], ci[7]]);
            out.push(ControlInfo {
                cid,
                tid,
                flags: ci[8],
                flags2: ci[12],
            });
        }
    }
    out
}

fn set_cid_reporting(
    device: &HidDevice,
    dev_idx: u8,
    reprog_idx: u8,
    cid: u16,
    flags: u8,
) -> bool {
    let payload = [
        (cid >> 8) as u8,
        (cid & 0xFF) as u8,
        flags,
        0x00,
        0x00,
    ];
    hidpp_request(device, dev_idx, reprog_idx, 0x03, &payload, 1200).is_some()
}

fn classify_pid(pid: u16, product_str: Option<&str>) -> Option<(&'static str, bool)> {
    if let Some(&(_, label, is_bt)) = KNOWN_PIDS.iter().find(|&&(p, _, _)| p == pid) {
        return Some((label, is_bt));
    }
    if let Some(name) = product_str {
        if name.to_ascii_lowercase().contains("spotlight") {
            return Some(("Logitech Spotlight", pid >= 0xB000 && pid < 0xC000));
        }
    }
    None
}

fn open_spotlight_session(api: &mut HidApi, verbose: bool) -> Option<ActiveSession> {
    if api.refresh_devices().is_err() {
        return None;
    }

    // Collect candidate Logitech HID++ interfaces, preferring FF43/0202 (BLE) and FF00/0002 (USB).
    struct Candidate {
        path: std::ffi::CString,
        pid: u16,
        label: &'static str,
        is_bt: bool,
        priority: u8,
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut usb_short_paths: Vec<(u16, std::ffi::CString)> = Vec::new();
    for dev in api.device_list() {
        if dev.vendor_id() != LOGITECH_VID {
            continue;
        }
        let Some((label, is_bt)) = classify_pid(dev.product_id(), dev.product_string()) else {
            continue;
        };

        let up = dev.usage_page();
        let u = dev.usage();
        if !is_bt && up == 0xFF00 && u == 0x0001 {
            usb_short_paths.push((dev.product_id(), dev.path().to_owned()));
            continue;
        }
        let priority = if up == 0xFF43 && u == 0x0202 {
            0 // Exact BLE HID++ 2.0 long report
        } else if up == 0xFF00 && u == 0x0002 {
            1 // Exact USB HID++ 2.0 long report
        } else if up == 0xFF43 || up == 0xFF00 {
            2 // Other Logitech vendor page
        } else if up == 0 && (is_bt || dev.interface_number() >= 2) {
            3 // Linux hidraw fallback (BLE often reports usage_page=0, interface_number=-1)
        } else {
            continue;
        };

        candidates.push(Candidate {
            path: dev.path().to_owned(),
            pid: dev.product_id(),
            label,
            is_bt,
            priority,
        });
    }

    candidates.sort_by_key(|c| c.priority);

    'cand: for cand in candidates {
        let Ok(device) = api.open_path(&cand.path) else {
            continue;
        };

        // For USB receivers (e.g. 046D:C53E), also open the short-report HID++ 1.0
        // collection (UP=0xFF00 U=0x0001) to enable wireless connect/wake notifications
        // and query how many paired slots exist so we don't waste time probing empty slots.
        let mut short_device: Option<HidDevice> = None;
        let mut usb_paired_count: Option<u8> = None;
        if !cand.is_bt {
            if let Some((_, spath)) = usb_short_paths.iter().find(|&&(p, _)| p == cand.pid) {
                if let Ok(sdev) = api.open_path(spath) {
                    // Enable receiver wireless notifications: reg 0x00, bit 0 (0x01) in byte 4
                    let _ = sdev.write(&[0x10, 0xFF, 0x80, 0x00, 0x00, 0x01, 0x00]);
                    let mut sbuf = [0u8; 16];
                    let _ = sdev.read_timeout(&mut sbuf, 120);
                    // Query paired device count: reg 0x02
                    if sdev.write(&[0x10, 0xFF, 0x81, 0x02, 0x00, 0x00, 0x00]).is_ok() {
                        if let Ok(n) = sdev.read_timeout(&mut sbuf, 150) {
                            if n >= 6 && sbuf[0] == 0x10 && sbuf[2] == 0x81 && sbuf[3] == 0x02 {
                                usb_paired_count = Some(sbuf[5].clamp(1, 6));
                            }
                        }
                    }
                    short_device = Some(sdev);
                }
            }
        }

        let probe_indices: Vec<u8> = if cand.is_bt {
            vec![0xFF, 0x01]
        } else {
            let max_slot = usb_paired_count.unwrap_or(2);
            let mut v: Vec<u8> = (1..=max_slot).collect();
            v.push(0xFF);
            v
        };

        let ping_timeout = if cand.is_bt { 800 } else { 300 };
        for &dev_idx in &probe_indices {
            let Some(ping) =
                hidpp_request(&device, dev_idx, 0x00, 0x01, &[0x00, 0x00, 0x55], ping_timeout)
            else {
                continue;
            };
            if ping[6] != 0x55 {
                continue;
            }
            let proto_ver = format!("{}.{}", ping[4], ping[5]);

            let reprog_idx = get_feature_index(&device, dev_idx, FEAT_REPROG_CONTROLS_V4)
                .or_else(|| get_feature_index(&device, dev_idx, FEAT_REPROG_CONTROLS_V4));
            if reprog_idx.is_none() {
                // Do not accept a half-initialized BLE wake where 0x1B04 timed out;
                // retry cleanly on the next scan instead of showing a fake Connected state.
                crate::diag::log(&format!(
                    "HID++ open warning: ping ok (v{}, {:04X}:{:04X}) but 0x1B04 lookup timed out — retrying",
                    proto_ver, LOGITECH_VID, cand.pid
                ));
                continue;
            }
            let wireless_idx = get_feature_index(&device, dev_idx, FEAT_WIRELESS_DEVICE_STATUS);
            let battery_idx = get_feature_index(&device, dev_idx, FEAT_BATTERY_STATUS);
            let unified_battery_idx = get_feature_index(&device, dev_idx, FEAT_UNIFIED_BATTERY);
            let _ = get_feature_index(&device, dev_idx, FEAT_FEATURE_SET);
            let _ = FEAT_ROOT;

            let info = ConnectedRemote {
                label: cand.label.to_string(),
                transport: if cand.is_bt { "Bluetooth" } else { "USB" },
                vid_pid: format!("{:04X}:{:04X}", LOGITECH_VID, cand.pid),
                protocol_version: proto_ver,
                battery_percent: None,
                charging: false,
                diverted_ok: false,
            };

            let mut session = ActiveSession {
                device,
                short_device,
                dev_idx,
                reprog_idx,
                wireless_idx,
                battery_idx,
                unified_battery_idx,
                diverted_cids: Vec::new(),
                info,
            };

            let _ = session.query_battery();
            if !session.apply_diversion(verbose) {
                std::thread::sleep(Duration::from_millis(200));
                if !session.apply_diversion(verbose) {
                    crate::diag::log(&format!(
                        "HID++ open warning: 0x1B04 diversion failed twice on {:04X}:{:04X} — retrying",
                        LOGITECH_VID, cand.pid
                    ));
                    continue 'cand;
                }
            }
            return Some(session);
        }
    }

    None
}

/// Print all Logitech HID devices visible to `hidapi`.
pub fn print_hid_devices() {
    match HidApi::new() {
        Ok(api) => {
            let mut count = 0;
            for dev in api.device_list() {
                if dev.vendor_id() == LOGITECH_VID {
                    count += 1;
                    let match_tag = classify_pid(dev.product_id(), dev.product_string())
                        .map(|(l, bt)| format!("MATCH: {} ({})", l, if bt { "BT" } else { "USB" }))
                        .unwrap_or_else(|| "Logitech".to_string());
                    println!(
                        "  [{}] VID={:04X} PID={:04X} UP=0x{:04X} U=0x{:04X} if={} product={:?} path={:?}",
                        match_tag,
                        dev.vendor_id(),
                        dev.product_id(),
                        dev.usage_page(),
                        dev.usage(),
                        dev.interface_number(),
                        dev.product_string().unwrap_or(""),
                        dev.path(),
                    );
                }
            }
            if count == 0 {
                println!("No Logitech HID devices detected. Make sure your Spotlight is paired or USB receiver is plugged in.");
            }
        }
        Err(err) => {
            eprintln!("Failed to initialize hidapi: {}", err);
        }
    }
}

/// Interactive console test mode (`--test-remote`) to verify live button & gyro events.
pub fn run_test_remote(duration_secs: Option<u64>) {
    println!("Spotlight HID++ 2.0 live tester");
    println!("Connecting to Logitech Spotlight (Bluetooth / USB)...");
    let Ok(mut api) = HidApi::new() else {
        eprintln!("Failed to initialize hidapi.");
        return;
    };

    let Some(mut session) = open_spotlight_session(&mut api, true) else {
        println!("Could not open Spotlight HID++ channel.");
        println!("Tips: press a button on the Spotlight to wake it, and make sure Logitech Presentation isn't blocking it.");
        return;
    };

    println!(
        "Connected: {} ({}, {}) HID++ v{}, Battery={:?}%, Diverted={}",
        session.info.label,
        session.info.transport,
        session.info.vid_pid,
        session.info.protocol_version,
        session.info.battery_percent,
        session.info.diverted_ok
    );
    println!("Press Top button (hold/move), Double-tap Top, Next, Back...");
    if let Some(s) = duration_secs {
        println!("Listening for {} seconds...", s);
    } else {
        println!("Press Ctrl+C to exit.");
    }

    let start = Instant::now();
    let mut tracker = ButtonTracker::new();
    let mut buf = [0u8; 64];

    loop {
        if let Some(s) = duration_secs {
            if start.elapsed() >= Duration::from_secs(s) {
                break;
            }
        }
        match session.device.read_timeout(&mut buf, 200) {
            Ok(len) if len >= 7 => {
                let hex: Vec<String> = buf[..len.min(20)]
                    .iter()
                    .map(|b| format!("{:02X}", b))
                    .collect();
                let events = process_report(&mut session, &mut tracker, &buf[..len]);
                if events.is_empty() {
                    println!("  RAW [{}]: {}", len, hex.join(" "));
                } else {
                    for ev in events {
                        println!("  EVENT {:?}  (raw: {})", ev, hex.join(" "));
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                println!("  Read error (remote disconnected/asleep?): {}", err);
                break;
            }
        }
    }

    println!("Restoring Spotlight default button state...");
    session.restore_defaults();
}

/// Tracks press/release state and software double-tap detection across HID++ reports.
struct ButtonTracker {
    pointer_held: bool,
    double_tap_held: bool,
    click_held: bool,
    last_tap_at: Option<Instant>,
    last_mode_toggle_at: Option<Instant>,
    press_started_at: Option<Instant>,
    press_motion_accum: i32,
}

impl ButtonTracker {
    fn new() -> Self {
        Self {
            pointer_held: false,
            double_tap_held: false,
            click_held: false,
            last_tap_at: None,
            last_mode_toggle_at: None,
            press_started_at: None,
            press_motion_accum: 0,
        }
    }

    fn handle_pressed_cids(&mut self, cids: &[u16]) -> Vec<RemoteEvent> {
        let mut events = Vec::new();
        let now = Instant::now();

        let has_pointer = cids.contains(&CID_POINTER_HOLD);
        let has_double_tap = cids.contains(&CID_TOP_DOUBLE_TAP);
        let has_click = cids.contains(&CID_LEFT_CLICK);

        // 1) Hardware double-tap CID (0x00DF)
        if has_double_tap && !self.double_tap_held {
            self.double_tap_held = true;
            let debounced = self
                .last_mode_toggle_at
                .map(|t| now.duration_since(t) < Duration::from_millis(350))
                .unwrap_or(false);
            if !debounced {
                self.last_mode_toggle_at = Some(now);
                self.last_tap_at = None;
                events.push(RemoteEvent::ToggleMode);
            }
        } else if !has_double_tap {
            self.double_tap_held = false;
        }

        // 2) Hardware short-click CID (0x0050) — also detect double-tap if two
        //    quick top-button taps arrive within 450 ms!
        if has_click && !self.click_held {
            self.click_held = true;
            if let Some(prev) = self.last_tap_at {
                if now.duration_since(prev) <= Duration::from_millis(450) {
                    let debounced = self
                        .last_mode_toggle_at
                        .map(|t| now.duration_since(t) < Duration::from_millis(350))
                        .unwrap_or(false);
                    if !debounced {
                        self.last_mode_toggle_at = Some(now);
                        self.last_tap_at = None;
                        events.push(RemoteEvent::ToggleMode);
                    }
                } else {
                    self.last_tap_at = Some(now);
                }
            } else {
                self.last_tap_at = Some(now);
            }
        } else if !has_click {
            self.click_held = false;
        }

        // 3) Top pointer hold CID (0x00D8)
        if has_pointer && !self.pointer_held {
            self.pointer_held = true;
            self.press_started_at = Some(now);
            self.press_motion_accum = 0;
            events.push(RemoteEvent::PointerPressed);
        } else if !has_pointer && self.pointer_held {
            self.pointer_held = false;
            events.push(RemoteEvent::PointerReleased);

            // If it was a very brief tap (<260 ms with tiny motion), also count it
            // toward software double-tap detection in case firmware emits two 0x00D8
            // taps rather than 0x00DF/0x0050.
            let was_quick_tap = self
                .press_started_at
                .map(|t| now.duration_since(t) <= Duration::from_millis(260))
                .unwrap_or(false)
                && self.press_motion_accum < 40;
            if was_quick_tap {
                if let Some(prev) = self.last_tap_at {
                    if now.duration_since(prev) <= Duration::from_millis(450) {
                        let debounced = self
                            .last_mode_toggle_at
                            .map(|t| now.duration_since(t) < Duration::from_millis(350))
                            .unwrap_or(false);
                        if !debounced {
                            self.last_mode_toggle_at = Some(now);
                            self.last_tap_at = None;
                            events.push(RemoteEvent::ToggleMode);
                        }
                    } else {
                        self.last_tap_at = Some(now);
                    }
                } else {
                    self.last_tap_at = Some(now);
                }
            }
        }

        events
    }

    fn note_motion(&mut self, dx: i16, dy: i16) {
        self.press_motion_accum = self
            .press_motion_accum
            .saturating_add((dx as i32).abs() + (dy as i32).abs());
    }
}

fn process_report(
    session: &mut ActiveSession,
    tracker: &mut ButtonTracker,
    buf: &[u8],
) -> Vec<RemoteEvent> {
    let mut events = Vec::new();
    if buf.len() < 7 || (buf[0] != REPORT_ID_LONG && buf[0] != REPORT_ID_SHORT) {
        return events;
    }
    // On USB receivers (dev_idx 1..=6), match dev_idx strictly; on direct BLE
    // (dev_idx == 0xFF), accept 0xFF, 0x00, or 0x01 in unsolicited notifications.
    if session.dev_idx != 0xFF && buf[1] != session.dev_idx {
        return events;
    }

    let feat_idx = buf[2];
    let event_id = buf[3] >> 4;
    let sw_id = buf[3] & 0x0F;

    // Ignore replies to our own synchronous commands.
    if sw_id == SW_ID {
        return events;
    }

    if Some(feat_idx) == session.reprog_idx {
        if event_id == 0x00 {
            // divertedButtonsEvent: up to 4 pressed 16-bit CIDs
            let mut cids = Vec::with_capacity(4);
            let slots = if buf[0] == REPORT_ID_SHORT { 1 } else { 4 };
            for slot in 0..slots {
                let off = 4 + slot * 2;
                if off + 1 < buf.len() {
                    let cid = u16::from_be_bytes([buf[off], buf[off + 1]]);
                    if cid != 0 {
                        cids.push(cid);
                    }
                }
            }
            events.extend(tracker.handle_pressed_cids(&cids));
        } else if event_id == 0x01 && buf.len() >= 8 {
            // divertedRawXYEvent: signed 16-bit big-endian dx, dy
            let dx = i16::from_be_bytes([buf[4], buf[5]]);
            let dy = i16::from_be_bytes([buf[6], buf[7]]);
            if dx != 0 || dy != 0 {
                if !tracker.pointer_held {
                    tracker.pointer_held = true;
                    tracker.press_started_at = Some(Instant::now());
                    tracker.press_motion_accum = 0;
                    events.push(RemoteEvent::PointerPressed);
                }
                tracker.note_motion(dx, dy);
                events.push(RemoteEvent::GyroDelta { dx, dy });
            }
        }
    } else if Some(feat_idx) == session.wireless_idx && event_id == 0x00 {
        // WirelessDeviceStatus broadcast: status 0x00 = link established / woke from sleep!
        if buf[4] == 0x00 {
            let ok = session.apply_diversion(false);
            crate::diag::log(&format!(
                "HID++ 0x1D4B WirelessDeviceStatus wake received -> re-divert ok={}",
                ok
            ));
            if let Some((pct, charging)) = session.query_battery() {
                events.push(RemoteEvent::BatteryUpdated {
                    percent: pct,
                    charging,
                });
            }
            events.push(RemoteEvent::StatusNote(if ok {
                "Spotlight woke up — re-synced".to_string()
            } else {
                "Spotlight woke up — diversion retry pending".to_string()
            }));
        }
    } else if Some(feat_idx) == session.battery_idx && event_id == 0x00 {
        let pct = buf[4];
        let charging = matches!(buf[6], 1 | 2 | 3);
        session.info.battery_percent = Some(pct);
        session.info.charging = charging;
        events.push(RemoteEvent::BatteryUpdated {
            percent: pct,
            charging,
        });
    } else if Some(feat_idx) == session.unified_battery_idx && event_id == 0x00 {
        let pct = buf[4];
        let charging = matches!(buf[6], 1 | 2 | 3);
        session.info.battery_percent = Some(pct);
        session.info.charging = charging;
        events.push(RemoteEvent::BatteryUpdated {
            percent: pct,
            charging,
        });
    }

    events
}

/// Start the background HID++ 2.0 worker thread.
/// Automatically reconnects on Bluetooth sleep/wake or USB hot-plug and
/// cleanly restores default button settings on shutdown.
pub fn start_worker<F>(
    stop_requested: Arc<AtomicBool>,
    resync_requested: Arc<AtomicBool>,
    force_reconnect_requested: Arc<AtomicBool>,
    hid_wake: Arc<(Mutex<bool>, Condvar)>,
    mut on_event: F,
) where
    F: FnMut(RemoteEvent) + Send + 'static,
{
    std::thread::spawn(move || {
        let mut api = match HidApi::new() {
            Ok(a) => a,
            Err(err) => {
                on_event(RemoteEvent::StatusNote(format!(
                    "HID init failed: {}",
                    err
                )));
                return;
            }
        };

        let mut session: Option<ActiveSession> = None;
        let mut tracker = ButtonTracker::new();
        let mut buf = [0u8; 64];
        let mut last_packet_at = Instant::now();
        let mut last_loop_wall = SystemTime::now();
        let mut hold_started_at: Option<Instant> = None;
        let mut hold_gyro_count: u32 = 0;
        // Exponential backoff when Spotlight is asleep/offline so idle HID polling uses ~0% CPU
        // while any wake event (Raw Input, WM_INPUT_DEVICE_CHANGE, WM_POWERBROADCAST, Re-sync)
        // interrupts the wait instantaneously via `hid_wake`.
        let mut offline_backoff_ms: u64 = 1000;

        let wait_offline = |dur_ms: u64| {
            if let Ok(mut woken) = hid_wake.0.lock() {
                if *woken {
                    *woken = false;
                    return;
                }
                let (mut guard, _) = hid_wake
                    .1
                    .wait_timeout(woken, Duration::from_millis(dur_ms))
                    .unwrap_or_else(|e| e.into_inner());
                *guard = false;
            } else {
                std::thread::sleep(Duration::from_millis(dur_ms));
            }
        };

        while !stop_requested.load(Ordering::Acquire) {
            // Detect system sleep / Modern Standby resume cross-platform via wall-clock jump:
            // on Windows BLE HOGP, already-open HID handles often go silently deaf across standby
            // while returning Ok(0) forever, so we MUST close and reopen a fresh handle on wake!
            let now_wall = SystemTime::now();
            if let Ok(wall_gap) = now_wall.duration_since(last_loop_wall) {
                if wall_gap >= Duration::from_secs(6) && session.is_some() {
                    crate::diag::log(&format!(
                        "HID++ wall-clock jump detected ({:.1}s) — forcing fresh handle reconnect",
                        wall_gap.as_secs_f32()
                    ));
                    force_reconnect_requested.store(true, Ordering::Release);
                }
            }
            last_loop_wall = now_wall;

            // Hard reconnect (Windows Modern Standby resume, Spotlight PnP arrival, sleep jump,
            // or user clicking "Re-sync Remote"): drop the stale HidDevice handle completely
            // and open a brand-new handle + re-apply 0x1B04 diversion.
            if force_reconnect_requested.swap(false, Ordering::AcqRel) {
                resync_requested.store(false, Ordering::Release);
                let was_connected = session.is_some();
                if tracker.pointer_held {
                    tracker.pointer_held = false;
                    on_event(RemoteEvent::PointerReleased);
                }
                hold_started_at = None;
                hold_gyro_count = 0;
                // Drop old handle first so Windows/Linux releases it cleanly before reopening.
                session = None;
                if let Some(s) = open_spotlight_session(&mut api, false) {
                    crate::diag::log(&format!(
                        "HID++ reconnected: {} ({}, {}) v{} reprog={:?} bat={:?}% diverted={}",
                        s.info.label,
                        s.info.transport,
                        s.info.vid_pid,
                        s.info.protocol_version,
                        s.reprog_idx,
                        s.info.battery_percent,
                        s.info.diverted_ok
                    ));
                    tracker = ButtonTracker::new();
                    last_packet_at = Instant::now();
                    offline_backoff_ms = 1000;
                    on_event(RemoteEvent::Connected(s.info.clone()));
                    on_event(RemoteEvent::StatusNote(
                        "Spotlight reconnected (mouse isolated)".to_string(),
                    ));
                    session = Some(s);
                } else {
                    if was_connected {
                        crate::diag::log("HID++ reconnect: Spotlight currently asleep/offline");
                        on_event(RemoteEvent::Disconnected);
                    }
                    offline_backoff_ms = 2000;
                    wait_offline(offline_backoff_ms);
                }
                continue;
            }

            if session.is_none() {
                if let Some(s) = open_spotlight_session(&mut api, false) {
                    crate::diag::log(&format!(
                        "HID++ connected: {} ({}, {}) v{} reprog={:?} bat={:?}% diverted={}",
                        s.info.label,
                        s.info.transport,
                        s.info.vid_pid,
                        s.info.protocol_version,
                        s.reprog_idx,
                        s.info.battery_percent,
                        s.info.diverted_ok
                    ));
                    tracker = ButtonTracker::new();
                    last_packet_at = Instant::now();
                    offline_backoff_ms = 1000;
                    on_event(RemoteEvent::Connected(s.info.clone()));
                    session = Some(s);
                } else {
                    wait_offline(offline_backoff_ms);
                    offline_backoff_ms = (offline_backoff_ms * 2).min(15_000);
                    continue;
                }
            }

            if resync_requested.swap(false, Ordering::AcqRel) {
                if let Some(s) = session.as_mut() {
                    let ok = s.ensure_diversion_active();
                    if ok {
                        last_packet_at = Instant::now();
                        if let Some((pct, charging)) = s.query_battery() {
                            on_event(RemoteEvent::BatteryUpdated {
                                percent: pct,
                                charging,
                            });
                        }
                        on_event(RemoteEvent::StatusNote(
                            "Spotlight synced (mouse isolated)".to_string(),
                        ));
                    } else {
                        crate::diag::log("HID++ soft resync failed — forcing full handle reopen");
                        force_reconnect_requested.store(true, Ordering::Release);
                        continue;
                    }
                }
            }

            // On USB receivers, also drain any non-blocking HID++ 1.0 Device Connection
            // notification (`0x10 <slot> 0x41 ...`) so waking the remote re-applies diversion!
            let mut usb_wake = false;
            if let Some(sdev) = session.as_ref().and_then(|s| s.short_device.as_ref()) {
                let mut sbuf = [0u8; 16];
                if let Ok(n) = sdev.read_timeout(&mut sbuf, 0) {
                    if n >= 5 && sbuf[0] == REPORT_ID_SHORT && sbuf[2] == 0x41 {
                        // Bit 6 of byte 4 = 0 means link established / woke up
                        if (sbuf[4] & 0x40) == 0 {
                            usb_wake = true;
                        }
                    }
                }
            }
            if usb_wake {
                crate::diag::log("HID++ USB 0x41 wake notification received");
                resync_requested.store(true, Ordering::Release);
            }

            let read_res = {
                let s = session.as_mut().unwrap();
                s.device.read_timeout(&mut buf, 60)
            };

            match read_res {
                Ok(len) if len >= 7 => {
                    last_packet_at = Instant::now();
                    let s = session.as_mut().unwrap();
                    let events = process_report(s, &mut tracker, &buf[..len]);
                    for ev in events {
                        match &ev {
                            RemoteEvent::PointerPressed => {
                                hold_started_at = Some(Instant::now());
                                hold_gyro_count = 0;
                            }
                            RemoteEvent::GyroDelta { .. } => {
                                hold_gyro_count = hold_gyro_count.saturating_add(1);
                            }
                            RemoteEvent::PointerReleased => {
                                let dur = hold_started_at
                                    .take()
                                    .map(|t| t.elapsed().as_secs_f32())
                                    .unwrap_or(0.0);
                                crate::diag::log(&format!(
                                    "Pointer hold ended ({:.2}s, {} gyro packets)",
                                    dur, hold_gyro_count
                                ));
                                hold_gyro_count = 0;
                            }
                            RemoteEvent::ToggleMode => {
                                crate::diag::log("Spotlight double-press: toggled Laser/Magnifier");
                            }
                            _ => {}
                        }
                        on_event(ev);
                    }
                }
                Ok(_) => {
                    // Timeout — if pointer is held with zero packets for >6s, verify the
                    // remote is still alive via ping so a dropped BT link never leaves
                    // the dot/magnifier stuck on screen.
                    if tracker.pointer_held && last_packet_at.elapsed() >= Duration::from_secs(6) {
                        let alive = session.as_ref().map(|s| s.ping()).unwrap_or(false);
                        last_packet_at = Instant::now();
                        if !alive {
                            crate::diag::log("HID++ hold watchdog ping failed — disconnecting");
                            tracker.pointer_held = false;
                            hold_started_at = None;
                            on_event(RemoteEvent::PointerReleased);
                            session = None;
                            on_event(RemoteEvent::Disconnected);
                        }
                    }
                }
                Err(err) => {
                    // Device disconnected or BLE link dropped.
                    crate::diag::log(&format!("HID++ read error: {} — disconnecting", err));
                    if tracker.pointer_held {
                        tracker.pointer_held = false;
                        hold_started_at = None;
                        on_event(RemoteEvent::PointerReleased);
                    }
                    session = None;
                    on_event(RemoteEvent::Disconnected);
                    std::thread::sleep(Duration::from_millis(600));
                }
            }
        }

        if let Some(s) = session {
            s.restore_defaults();
        }
    });
}
