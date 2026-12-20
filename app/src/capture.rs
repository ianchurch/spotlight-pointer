//! Cross-platform fast screen region capture for the Magnifier lens.
//!
//! - On Windows: uses a reusable top-down Win32 DIBSection + `BitBlt` of only
//!   the small region under the virtual pointer (~0.5 ms per frame). Combined
//!   with `WDA_EXCLUDEFROMCAPTURE` on our overlay HWND, this provides live
//!   60 FPS magnification (even over playing slide videos) with zero flicker
//!   and no self-capture artifacts.
//! - On Linux (Ubuntu X11): uses pure-Rust `x11rb` `get_image` to snapshot the
//!   clean target monitor right on button-press (before the magnifier lens is
//!   drawn) so the lens zooms smoothly at 60 FPS with zero flicker and no
//!   hall-of-mirrors effect.

use crate::platform::MonitorRect;

#[cfg(windows)]
mod imp {
    use super::MonitorRect;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;
    use winapi::shared::minwindef::DWORD;
    use winapi::shared::windef::{HBITMAP, HDC};
    use winapi::um::wingdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
    };
    use winapi::um::winuser::{GetDC, ReleaseDC};

    pub struct ScreenCapturer {
        mem_dc: HDC,
        bitmap: HBITMAP,
        bits: *mut u8,
        cap_w: u32,
        cap_h: u32,
    }

    impl ScreenCapturer {
        pub fn new() -> Self {
            Self {
                mem_dc: null_mut(),
                bitmap: null_mut(),
                bits: null_mut(),
                cap_w: 0,
                cap_h: 0,
            }
        }

        unsafe fn ensure_surface(&mut self, screen_dc: HDC, w: u32, h: u32) -> bool {
            if self.cap_w == w && self.cap_h == h && !self.mem_dc.is_null() && !self.bitmap.is_null()
            {
                return true;
            }
            self.release_surface();

            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                return false;
            }

            let mut bmi: BITMAPINFO = zeroed();
            bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as DWORD;
            bmi.bmiHeader.biWidth = w as i32;
            bmi.bmiHeader.biHeight = -(h as i32); // top-down DIB
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut winapi::ctypes::c_void = null_mut();
            let bmp = CreateDIBSection(
                screen_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                null_mut(),
                0,
            );
            if bmp.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                return false;
            }
            SelectObject(mem_dc, bmp as *mut _);
            self.mem_dc = mem_dc;
            self.bitmap = bmp;
            self.bits = bits as *mut u8;
            self.cap_w = w;
            self.cap_h = h;
            true
        }

        unsafe fn release_surface(&mut self) {
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap as *mut _);
                self.bitmap = null_mut();
            }
            if !self.mem_dc.is_null() {
                DeleteDC(self.mem_dc);
                self.mem_dc = null_mut();
            }
            self.bits = null_mut();
            self.cap_w = 0;
            self.cap_h = 0;
        }

        pub fn on_press(&mut self, _monitor: MonitorRect) {
            // Live capture via WDA_EXCLUDEFROMCAPTURE; no pre-snapshot needed.
        }

        pub fn on_release(&mut self) {}

        pub fn capture_region(
            &mut self,
            x: i32,
            y: i32,
            w: u32,
            h: u32,
        ) -> Option<egui::ColorImage> {
            let w = w.clamp(16, 1024);
            let h = h.clamp(16, 1024);
            unsafe {
                let screen_dc = GetDC(null_mut());
                if screen_dc.is_null() {
                    return None;
                }
                if !self.ensure_surface(screen_dc, w, h) {
                    ReleaseDC(null_mut(), screen_dc);
                    return None;
                }

                let ok = BitBlt(
                    self.mem_dc,
                    0,
                    0,
                    w as i32,
                    h as i32,
                    screen_dc,
                    x,
                    y,
                    SRCCOPY,
                );
                ReleaseDC(null_mut(), screen_dc);
                if ok == 0 {
                    return None;
                }

                let pixel_count = (w as usize) * (h as usize);
                let src = std::slice::from_raw_parts(self.bits, pixel_count * 4);
                let mut pixels = Vec::with_capacity(pixel_count);
                for chunk in src.chunks_exact(4) {
                    // BGRA -> RGBA (opaque)
                    pixels.push(egui::Color32::from_rgb(chunk[2], chunk[1], chunk[0]));
                }
                Some(egui::ColorImage {
                    size: [w as usize, h as usize],
                    pixels,
                })
            }
        }
    }

    impl Drop for ScreenCapturer {
        fn drop(&mut self) {
            unsafe {
                self.release_surface();
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::MonitorRect;
    use std::collections::HashMap;
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
    use x11rb::rust_connection::RustConnection;

    /// Lifecycle status of the Wayland xdg-desktop-portal + PipeWire screen capture stream.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum WaylandCaptureStatus {
        Idle = 0,
        PendingApproval = 1,
        Active = 2,
        DeniedOrUnavailable = 3,
    }

    impl WaylandCaptureStatus {
        fn from_u8(v: u8) -> Self {
            match v {
                1 => Self::PendingApproval,
                2 => Self::Active,
                3 => Self::DeniedOrUnavailable,
                _ => Self::Idle,
            }
        }
    }

    struct RawFrame {
        left: i32,
        top: i32,
        logical_w: i32,
        logical_h: i32,
        width: usize,
        height: usize,
        bgrx: Arc<Vec<u8>>,
    }

    struct PortalRuntime {
        status: AtomicU8,
        /// While true (or before `resume_after`), incoming PipeWire frames are dropped
        /// so our own Magnifier overlay window can never cause hall-of-mirrors recursion.
        paused: AtomicBool,
        resume_after: Mutex<Option<Instant>>,
        latest_frame: Mutex<Option<RawFrame>>,
        /// Keeps the D-Bus connection alive (closing it closes the ScreenCast session).
        dbus_conn: Mutex<Option<zbus::blocking::Connection>>,
        gst_child: Mutex<Option<Child>>,
        new_restore_token: Mutex<Option<String>>,
        stop_reader: AtomicBool,
    }

    impl PortalRuntime {
        fn new() -> Self {
            Self {
                status: AtomicU8::new(WaylandCaptureStatus::Idle as u8),
                paused: AtomicBool::new(false),
                resume_after: Mutex::new(None),
                latest_frame: Mutex::new(None),
                dbus_conn: Mutex::new(None),
                gst_child: Mutex::new(None),
                new_restore_token: Mutex::new(None),
                stop_reader: AtomicBool::new(false),
            }
        }
    }

    static PORTAL_RT: OnceLock<PortalRuntime> = OnceLock::new();

    fn rt() -> &'static PortalRuntime {
        PORTAL_RT.get_or_init(PortalRuntime::new)
    }

    pub fn wayland_capture_status() -> WaylandCaptureStatus {
        WaylandCaptureStatus::from_u8(rt().status.load(Ordering::Acquire))
    }

    pub fn take_new_wayland_restore_token() -> Option<String> {
        rt().new_restore_token.lock().ok().and_then(|mut g| g.take())
    }

    pub fn shutdown_wayland_capture() {
        let r = rt();
        r.stop_reader.store(true, Ordering::Release);
        if let Ok(mut g) = r.gst_child.lock() {
            if let Some(mut child) = g.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Ok(mut g) = r.dbus_conn.lock() {
            *g = None;
        }
        if let Ok(mut g) = r.latest_frame.lock() {
            *g = None;
        }
        r.status
            .store(WaylandCaptureStatus::Idle as u8, Ordering::Release);
    }

    /// Tear down any active Wayland ScreenCast stream and prompt the user to pick
    /// a new screen/projector (e.g. after plugging into a lecture-hall projector).
    pub fn restart_wayland_portal_capture() {
        shutdown_wayland_capture();
        start_wayland_portal_capture(None, true);
    }

    /// Start (or retry) Wayland xdg-desktop-portal ScreenCast + PipeWire capture on a
    /// background thread so the UI and Laser Pointer never block.
    /// If `saved_token` is `Some`, GNOME restores the stream silently with zero popups.
    pub fn start_wayland_portal_capture(saved_token: Option<String>, force_retry: bool) {
        let r = rt();
        let cur = wayland_capture_status();
        if cur == WaylandCaptureStatus::Active || cur == WaylandCaptureStatus::PendingApproval {
            return;
        }
        if cur == WaylandCaptureStatus::DeniedOrUnavailable && !force_retry {
            return;
        }
        r.status.store(
            WaylandCaptureStatus::PendingApproval as u8,
            Ordering::Release,
        );
        r.stop_reader.store(false, Ordering::Release);

        std::thread::spawn(move || {
            match negotiate_portal_screencast(saved_token) {
                Ok((conn, child, stdout, meta)) => {
                    if let Ok(mut g) = r.dbus_conn.lock() {
                        *g = Some(conn);
                    }
                    if let Ok(mut g) = r.gst_child.lock() {
                        *g = Some(child);
                    }
                    r.status
                        .store(WaylandCaptureStatus::Active as u8, Ordering::Release);
                    crate::diag::log(&format!(
                        "Wayland PipeWire Magnifier active: {}x{} @ ({},{})",
                        meta.width, meta.height, meta.left, meta.top
                    ));
                    run_pipewire_frame_reader(stdout, meta);
                }
                Err(err) => {
                    crate::diag::log(&format!(
                        "Wayland PipeWire Magnifier unavailable: {}",
                        err
                    ));
                    r.status.store(
                        WaylandCaptureStatus::DeniedOrUnavailable as u8,
                        Ordering::Release,
                    );
                }
            }
        });
    }

    struct StreamMeta {
        left: i32,
        top: i32,
        logical_w: i32,
        logical_h: i32,
        width: usize,
        height: usize,
    }

    fn portal_request_call(
        conn: &zbus::blocking::Connection,
        method: &str,
        token: &str,
        call_fn: impl FnOnce() -> zbus::Result<zbus::Message>,
    ) -> Result<HashMap<String, zbus::zvariant::OwnedValue>, String> {
        let unique = conn
            .unique_name()
            .ok_or("D-Bus connection has no unique name")?
            .as_str()
            .trim_start_matches(':')
            .replace('.', "_");
        let req_path = format!("/org/freedesktop/portal/desktop/request/{}/{}", unique, token);
        let req_proxy = zbus::blocking::Proxy::new(
            conn,
            "org.freedesktop.portal.Desktop",
            req_path.as_str(),
            "org.freedesktop.portal.Request",
        )
        .map_err(|e| format!("Request proxy failed for {}: {}", method, e))?;

        let mut signals = req_proxy
            .receive_signal("Response")
            .map_err(|e| format!("Subscribe Response failed for {}: {}", method, e))?;

        call_fn().map_err(|e| format!("Portal {} call failed: {}", method, e))?;

        let msg = signals
            .next()
            .ok_or_else(|| format!("Portal {} closed before Response", method))?;
        let (code, results): (u32, HashMap<String, zbus::zvariant::OwnedValue>) = msg
            .body()
            .deserialize()
            .map_err(|e| format!("Portal {} Response decode failed: {}", method, e))?;

        if code != 0 {
            return Err(format!("Portal {} cancelled or failed (code={})", method, code));
        }
        Ok(results)
    }

    fn negotiate_portal_screencast(
        saved_token: Option<String>,
    ) -> Result<(zbus::blocking::Connection, Child, std::process::ChildStdout, StreamMeta), String>
    {
        use zbus::zvariant::{ObjectPath, OwnedFd, OwnedValue, Value};

        let conn = zbus::blocking::Connection::session()
            .map_err(|e| format!("Session D-Bus connect failed: {}", e))?;
        let sc_proxy = zbus::blocking::Proxy::new(
            &conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.ScreenCast",
        )
        .map_err(|e| format!("ScreenCast proxy failed: {}", e))?;

        let pid = std::process::id();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);

        // 1) CreateSession
        let tok1 = format!("sp_cs_{}_{}", pid, nonce);
        let sess_tok = format!("sp_sess_{}_{}", pid, nonce);
        let mut opts1: HashMap<&str, Value<'_>> = HashMap::new();
        opts1.insert("handle_token", Value::from(tok1.as_str()));
        opts1.insert("session_handle_token", Value::from(sess_tok.as_str()));
        let res1 = portal_request_call(&conn, "CreateSession", &tok1, || {
            sc_proxy.call_method("CreateSession", &(opts1,))
        })?;
        let session_handle_str: String = res1
            .get("session_handle")
            .ok_or_else(|| "CreateSession response missing session_handle".to_string())
            .and_then(|v| {
                let cloned = v.try_clone().map_err(|e| e.to_string())?;
                String::try_from(cloned).map_err(|e| e.to_string())
            })?;
        let session_path = ObjectPath::try_from(session_handle_str.as_str())
            .map_err(|e| format!("Invalid session_handle path: {}", e))?;

        // 2) SelectSources (monitor, hidden cursor, persistent restore token)
        let tok2 = format!("sp_ss_{}_{}", pid, nonce);
        let mut opts2: HashMap<&str, Value<'_>> = HashMap::new();
        opts2.insert("handle_token", Value::from(tok2.as_str()));
        opts2.insert("types", Value::from(1u32)); // 1 = MONITOR
        opts2.insert("multiple", Value::from(false));
        opts2.insert("cursor_mode", Value::from(1u32)); // 1 = HIDDEN (no OS cursor in lens)
        opts2.insert("persist_mode", Value::from(2u32)); // 2 = PERSISTENT across restarts
        if let Some(ref tok) = saved_token {
            if !tok.is_empty() {
                opts2.insert("restore_token", Value::from(tok.as_str()));
            }
        }
        let _ = portal_request_call(&conn, "SelectSources", &tok2, || {
            sc_proxy.call_method("SelectSources", &(session_path.clone(), opts2))
        })?;

        // 3) Start
        let tok3 = format!("sp_st_{}_{}", pid, nonce);
        let mut opts3: HashMap<&str, Value<'_>> = HashMap::new();
        opts3.insert("handle_token", Value::from(tok3.as_str()));
        let res3 = portal_request_call(&conn, "Start", &tok3, || {
            sc_proxy.call_method("Start", &(session_path.clone(), "", opts3))
        })?;

        if let Some(tok_val) = res3.get("restore_token") {
            if let Ok(cloned) = tok_val.try_clone() {
                if let Ok(tok_str) = String::try_from(cloned) {
                    if !tok_str.is_empty() {
                        if let Ok(mut g) = rt().new_restore_token.lock() {
                            *g = Some(tok_str);
                        }
                    }
                }
            }
        }

        let streams_val = res3
            .get("streams")
            .ok_or("Start response missing streams")?
            .try_clone()
            .map_err(|e| format!("Clone streams failed: {}", e))?;
        let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
            Vec::try_from(streams_val).map_err(|e| format!("Decode streams failed: {}", e))?;
        let (node_id, props) = streams
            .into_iter()
            .next()
            .ok_or("Portal returned empty streams list")?;

        // Read logical stream position & size from portal metadata (fallback to primary monitor)
        let mons = crate::platform::enumerate_monitors();
        let fallback_mon = mons
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| mons.first())
            .cloned()
            .unwrap_or_default();

        let (pos_x, pos_y) = props
            .get("position")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| <(i32, i32)>::try_from(v).ok())
            .unwrap_or((fallback_mon.left, fallback_mon.top));
        let (size_w, size_h) = props
            .get("size")
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| <(i32, i32)>::try_from(v).ok())
            .unwrap_or((fallback_mon.width, fallback_mon.height));

        let cap_w = size_w.clamp(320, 3840) as usize;
        let cap_h = size_h.clamp(240, 2160) as usize;

        // 4) OpenPipeWireRemote -> raw PipeWire FD
        let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let fd_reply = sc_proxy
            .call_method("OpenPipeWireRemote", &(session_path, empty_opts))
            .map_err(|e| format!("OpenPipeWireRemote failed: {}", e))?;
        let pw_fd: OwnedFd = fd_reply
            .body()
            .deserialize()
            .map_err(|e| format!("Decode PipeWire FD failed: {}", e))?;
        let raw_fd = pw_fd.as_raw_fd();

        // 5) Spawn GStreamer pipewiresrc -> raw BGRx frames on stdout
        let mut cmd = Command::new("gst-launch-1.0");
        cmd.args([
            "-q",
            "pipewiresrc",
            "fd=3",
            &format!("path={}", node_id),
            "do-timestamp=true",
            "!",
            "queue",
            "leaky=downstream",
            "max-size-buffers=1",
            "!",
            "videoconvert",
            "!",
            "videoscale",
            "!",
            &format!("video/x-raw,format=BGRx,width={},height={}", cap_w, cap_h),
            "!",
            "fdsink",
            "fd=1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        unsafe {
            cmd.pre_exec(move || {
                if raw_fd != 3 {
                    if libc::dup2(raw_fd, 3) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else {
                    let flags = libc::fcntl(3, libc::F_GETFD);
                    if flags >= 0 {
                        let _ = libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                    }
                }
                Ok(())
            });
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn gst-launch-1.0 (install gstreamer1.0-pipewire): {}", e))?;
        let stdout = child
            .stdout
            .take()
            .ok_or("gst-launch-1.0 stdout pipe missing")?;

        let meta = StreamMeta {
            left: pos_x,
            top: pos_y,
            logical_w: size_w.max(320),
            logical_h: size_h.max(240),
            width: cap_w,
            height: cap_h,
        };
        Ok((conn, child, stdout, meta))
    }

    fn run_pipewire_frame_reader(mut stdout: std::process::ChildStdout, meta: StreamMeta) {
        let r = rt();
        let frame_bytes = meta.width * meta.height * 4;
        let mut buf = vec![0u8; frame_bytes];

        while !r.stop_reader.load(Ordering::Acquire) {
            if stdout.read_exact(&mut buf).is_err() {
                break;
            }
            // Skip storing frames while our Magnifier lens is visible (or just unmapped)
            // so the lens can NEVER self-capture!
            if r.paused.load(Ordering::Acquire) {
                continue;
            }
            if let Ok(g) = r.resume_after.lock() {
                if let Some(until) = *g {
                    if Instant::now() < until {
                        continue;
                    }
                }
            }
            let frame = RawFrame {
                left: meta.left,
                top: meta.top,
                logical_w: meta.logical_w,
                logical_h: meta.logical_h,
                width: meta.width,
                height: meta.height,
                bgrx: Arc::new(buf.clone()),
            };
            if let Ok(mut latest) = r.latest_frame.lock() {
                *latest = Some(frame);
            }
        }

        if !r.stop_reader.load(Ordering::Acquire) {
            crate::diag::log("Wayland PipeWire stream ended — will re-negotiate on next Magnifier use");
            r.status
                .store(WaylandCaptureStatus::Idle as u8, Ordering::Release);
        }
    }

    struct Snapshot {
        left: i32,
        top: i32,
        logical_w: i32,
        logical_h: i32,
        width: usize,
        height: usize,
        bgrx: Arc<Vec<u8>>,
    }

    pub struct ScreenCapturer {
        conn: Option<(RustConnection, usize)>,
        snapshot: Option<Snapshot>,
        is_wayland: bool,
        wayland_cli_unavailable: bool,
    }

    impl ScreenCapturer {
        pub fn new() -> Self {
            let is_wayland = crate::platform::is_wayland();
            let conn = x11rb::connect(None).ok();
            Self {
                conn,
                snapshot: None,
                is_wayland,
                wayland_cli_unavailable: false,
            }
        }

        fn decode_png_snapshot(bytes: &[u8], monitor: &MonitorRect) -> Option<Snapshot> {
            let rgba = image::load_from_memory(bytes).ok()?.into_rgba8();
            let (w, h) = rgba.dimensions();
            if w == 0 || h == 0 {
                return None;
            }
            let mut bgrx = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for px in rgba.pixels() {
                bgrx.push(px[2]);
                bgrx.push(px[1]);
                bgrx.push(px[0]);
                bgrx.push(255);
            }
            Some(Snapshot {
                left: monitor.left,
                top: monitor.top,
                logical_w: monitor.width.max(1),
                logical_h: monitor.height.max(1),
                width: w as usize,
                height: h as usize,
                bgrx: Arc::new(bgrx),
            })
        }

        fn capture_wayland_cli_snapshot(&mut self, monitor: &MonitorRect) -> Option<Snapshot> {
            // 1) wlroots compositors (Sway, Hyprland, COSMIC): fast silent PNG via `grim`
            if let Ok(out) = Command::new("grim").args(["-t", "png", "-"]).output() {
                if out.status.success() && !out.stdout.is_empty() {
                    if let Some(snap) = Self::decode_png_snapshot(&out.stdout, monitor) {
                        return Some(snap);
                    }
                }
            }

            // 2) Legacy GNOME / KDE screenshot utilities
            let tmp_path = PathBuf::from(format!(
                "/tmp/spotlight-pointer-cap-{}.png",
                std::process::id()
            ));
            let tmp_str = tmp_path.to_string_lossy().to_string();

            let tool_attempts: &[(&str, &[&str])] = &[
                ("gnome-screenshot", &["-f", &tmp_str]),
                ("spectacle", &["-b", "-n", "-f", "-o", &tmp_str]),
            ];
            for &(bin, args) in tool_attempts {
                let _ = std::fs::remove_file(&tmp_path);
                if let Ok(status) = Command::new(bin).args(args).status() {
                    if status.success() {
                        if let Ok(bytes) = std::fs::read(&tmp_path) {
                            let _ = std::fs::remove_file(&tmp_path);
                            if let Some(snap) = Self::decode_png_snapshot(&bytes, monitor) {
                                return Some(snap);
                            }
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&tmp_path);
            None
        }

        fn capture_x11_snapshot(&self, monitor: &MonitorRect) -> Option<Snapshot> {
            let (conn, screen_num) = self.conn.as_ref()?;
            let screen = &conn.setup().roots[*screen_num];
            let root = screen.root;
            let root_w = screen.width_in_pixels as i32;
            let root_h = screen.height_in_pixels as i32;

            let x = monitor.left.clamp(0, root_w.saturating_sub(1));
            let y = monitor.top.clamp(0, root_h.saturating_sub(1));
            let w = monitor.width.min(root_w - x).max(1) as u16;
            let h = monitor.height.min(root_h - y).max(1) as u16;

            let cookie = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    root,
                    x as i16,
                    y as i16,
                    w,
                    h,
                    u32::MAX,
                )
                .ok()?;
            let reply = cookie.reply().ok()?;
            let count = (w as usize) * (h as usize) * 4;
            if reply.data.len() < count {
                return None;
            }
            Some(Snapshot {
                left: x,
                top: y,
                logical_w: w as i32,
                logical_h: h as i32,
                width: w as usize,
                height: h as usize,
                bgrx: Arc::new(reply.data[..count].to_vec()),
            })
        }

        pub fn on_press(&mut self, monitor: MonitorRect) {
            if self.is_wayland {
                let r = rt();
                // Pause PipeWire frame updates immediately so our Magnifier lens is never self-captured.
                r.paused.store(true, Ordering::Release);

                if let Ok(g) = r.latest_frame.lock() {
                    if let Some(frame) = g.as_ref() {
                        self.snapshot = Some(Snapshot {
                            left: frame.left,
                            top: frame.top,
                            logical_w: frame.logical_w,
                            logical_h: frame.logical_h,
                            width: frame.width,
                            height: frame.height,
                            bgrx: Arc::clone(&frame.bgrx),
                        });
                        return;
                    }
                }

                // If PipeWire ScreenCast hasn't been initialized yet, try fast wlroots CLI (`grim`)
                // first; otherwise start the xdg-desktop-portal ScreenCast handshake asynchronously.
                if !self.wayland_cli_unavailable {
                    if let Some(snap) = self.capture_wayland_cli_snapshot(&monitor) {
                        self.snapshot = Some(snap);
                        return;
                    }
                    self.wayland_cli_unavailable = true;
                }

                if wayland_capture_status() == WaylandCaptureStatus::Idle {
                    let saved = crate::config::AppConfig::load().wayland_screencast_token;
                    start_wayland_portal_capture(saved, false);
                }
                self.snapshot = None;
            } else {
                self.snapshot = self.capture_x11_snapshot(&monitor);
            }
        }

        pub fn on_release(&mut self) {
            self.snapshot = None;
            if self.is_wayland {
                let r = rt();
                // Wait 80 ms after hiding the overlay so the compositor finishes removing
                // the magnifier window before accepting the next clean desktop frame.
                if let Ok(mut g) = r.resume_after.lock() {
                    *g = Some(Instant::now() + Duration::from_millis(80));
                }
                r.paused.store(false, Ordering::Release);
            }
        }

        pub fn capture_region(
            &mut self,
            x: i32,
            y: i32,
            w: u32,
            h: u32,
        ) -> Option<egui::ColorImage> {
            // If portal stream just became active mid-hold, grab its first frame lazily
            if self.snapshot.is_none() && self.is_wayland {
                let r = rt();
                if let Ok(g) = r.latest_frame.lock() {
                    if let Some(frame) = g.as_ref() {
                        self.snapshot = Some(Snapshot {
                            left: frame.left,
                            top: frame.top,
                            logical_w: frame.logical_w,
                            logical_h: frame.logical_h,
                            width: frame.width,
                            height: frame.height,
                            bgrx: Arc::clone(&frame.bgrx),
                        });
                    }
                }
            }

            let snap = self.snapshot.as_ref()?;
            let w = w.clamp(16, 1024) as usize;
            let h = h.clamp(16, 1024) as usize;
            let sx_scale = snap.width as f32 / snap.logical_w.max(1) as f32;
            let sy_scale = snap.height as f32 / snap.logical_h.max(1) as f32;
            let mut pixels = vec![egui::Color32::from_rgb(18, 20, 24); w * h];
            let src = &snap.bgrx;
            for row in 0..h {
                let sy = (((y + row as i32) - snap.top) as f32 * sy_scale).round() as i32;
                let sy_clamped = sy.clamp(0, (snap.height as i32).saturating_sub(1)) as usize;
                let sy_off = sy_clamped * snap.width;
                let dy_off = row * w;
                for col in 0..w {
                    let sx = (((x + col as i32) - snap.left) as f32 * sx_scale).round() as i32;
                    let sx_clamped = sx.clamp(0, (snap.width as i32).saturating_sub(1)) as usize;
                    let soff = (sy_off + sx_clamped) * 4;
                    pixels[dy_off + col] =
                        egui::Color32::from_rgb(src[soff + 2], src[soff + 1], src[soff]);
                }
            }
            Some(egui::ColorImage {
                size: [w, h],
                pixels,
            })
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::MonitorRect;

    pub struct ScreenCapturer;

    impl ScreenCapturer {
        pub fn new() -> Self {
            Self
        }
        pub fn on_press(&mut self, _monitor: MonitorRect) {}
        pub fn on_release(&mut self) {}
        pub fn capture_region(
            &mut self,
            _x: i32,
            _y: i32,
            _w: u32,
            _h: u32,
        ) -> Option<egui::ColorImage> {
            None
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::{
    restart_wayland_portal_capture, shutdown_wayland_capture, start_wayland_portal_capture,
    take_new_wayland_restore_token, wayland_capture_status, WaylandCaptureStatus,
};
pub use imp::ScreenCapturer;
