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
    use std::path::PathBuf;
    use std::process::Command;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
    use x11rb::rust_connection::RustConnection;

    struct Snapshot {
        mon: MonitorRect,
        width: usize,
        height: usize,
        pixels: Vec<egui::Color32>,
    }

    pub struct ScreenCapturer {
        conn: Option<(RustConnection, usize)>,
        snapshot: Option<Snapshot>,
        is_wayland: bool,
        wayland_capture_unavailable: bool,
    }

    impl ScreenCapturer {
        pub fn new() -> Self {
            let is_wayland = crate::platform::is_wayland();
            let conn = x11rb::connect(None).ok();
            Self {
                conn,
                snapshot: None,
                is_wayland,
                wayland_capture_unavailable: false,
            }
        }

        fn decode_png_snapshot(bytes: &[u8], monitor: MonitorRect) -> Option<Snapshot> {
            let rgba = image::load_from_memory(bytes).ok()?.into_rgba8();
            let (w, h) = rgba.dimensions();
            if w == 0 || h == 0 {
                return None;
            }
            let mut pixels = Vec::with_capacity((w as usize) * (h as usize));
            for px in rgba.pixels() {
                pixels.push(egui::Color32::from_rgb(px[0], px[1], px[2]));
            }
            Some(Snapshot {
                mon: monitor,
                width: w as usize,
                height: h as usize,
                pixels,
            })
        }

        fn capture_wayland_snapshot(&mut self, monitor: &MonitorRect) -> Option<Snapshot> {
            // 1) wlroots compositors (Sway, Hyprland, COSMIC): fast silent PNG via `grim`
            if let Ok(out) = Command::new("grim").args(["-t", "png", "-"]).output() {
                if out.status.success() && !out.stdout.is_empty() {
                    if let Some(snap) = Self::decode_png_snapshot(&out.stdout, monitor.clone()) {
                        return Some(snap);
                    }
                }
            }

            // 2) GNOME / KDE screenshot utilities (non-interactive)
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
                            if let Some(snap) = Self::decode_png_snapshot(&bytes, monitor.clone()) {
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
            let count = (w as usize) * (h as usize);
            if reply.data.len() < count * 4 {
                return None;
            }
            let mut pixels = Vec::with_capacity(count);
            for chunk in reply.data[..count * 4].chunks_exact(4) {
                pixels.push(egui::Color32::from_rgb(chunk[2], chunk[1], chunk[0]));
            }
            Some(Snapshot {
                mon: MonitorRect {
                    left: x,
                    top: y,
                    width: w as i32,
                    height: h as i32,
                    name: monitor.name.clone(),
                    friendly_name: monitor.friendly_name.clone(),
                    is_primary: monitor.is_primary,
                    is_internal: monitor.is_internal,
                    dpi_scale: monitor.dpi_scale,
                },
                width: w as usize,
                height: h as usize,
                pixels,
            })
        }

        pub fn on_press(&mut self, monitor: MonitorRect) {
            if self.is_wayland {
                if !self.wayland_capture_unavailable {
                    if let Some(snap) = self.capture_wayland_snapshot(&monitor) {
                        self.snapshot = Some(snap);
                        return;
                    }
                    // Avoid spawning failing screenshot commands on every hold if no
                    // silent Wayland screenshot tool is installed on this session.
                    self.wayland_capture_unavailable = true;
                    crate::diag::log(
                        "Wayland magnifier: no silent capture tool (grim/gnome-screenshot/spectacle) available; using spotlight highlight ring",
                    );
                }
                self.snapshot = None;
            } else {
                self.snapshot = self.capture_x11_snapshot(&monitor);
            }
        }

        pub fn on_release(&mut self) {
            self.snapshot = None;
        }

        pub fn capture_region(
            &mut self,
            x: i32,
            y: i32,
            w: u32,
            h: u32,
        ) -> Option<egui::ColorImage> {
            let snap = self.snapshot.as_ref()?;
            let w = w.clamp(16, 1024) as usize;
            let h = h.clamp(16, 1024) as usize;
            // Support snapshots whose pixel dimensions differ from logical monitor coords (HiDPI Wayland)
            let sx_scale = snap.width as f32 / snap.mon.width.max(1) as f32;
            let sy_scale = snap.height as f32 / snap.mon.height.max(1) as f32;
            let mut pixels = vec![egui::Color32::from_rgb(18, 20, 24); w * h];
            for row in 0..h {
                let sy = (((y + row as i32) - snap.mon.top) as f32 * sy_scale).round() as i32;
                if sy < 0 || sy >= snap.height as i32 {
                    continue;
                }
                let sy_off = (sy as usize) * snap.width;
                let dy_off = row * w;
                for col in 0..w {
                    let sx = (((x + col as i32) - snap.mon.left) as f32 * sx_scale).round() as i32;
                    if sx < 0 || sx >= snap.width as i32 {
                        continue;
                    }
                    pixels[dy_off + col] = snap.pixels[sy_off + sx as usize];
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

pub use imp::ScreenCapturer;
