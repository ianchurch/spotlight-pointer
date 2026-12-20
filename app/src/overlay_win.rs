//! Native Windows per-pixel-alpha click-through overlay using `UpdateLayeredWindow`.
//!
//! Features:
//! - Three laser dot styles:
//!   1) `SoftLaser`: realistic fuzzy laser beam with luminous hot center + Gaussian falloff (no white border)
//!   2) `Solid`: crisp anti-aliased solid dot with soft glow (no white border)
//!   3) `WhiteBorder`: solid dot with high-contrast white outline ring
//! - Cached Red Dot pixel buffer: moving the dot only repositions the window (0.05 ms);
//!   holding steady uses 0% CPU.
//! - Live 60 FPS Magnifier via `BitBlt` + `WDA_EXCLUDEFROMCAPTURE` with edge-safe clamping
//!   (no stale edge pixels when pointing at monitor corners) and squared-distance fast path.

#![cfg(windows)]

use crate::config::{format_local_time, AppConfig, ClockPosition, DotStyle, PointerMode};
use crate::platform::MonitorRect;
use std::ffi::OsStr;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use winapi::shared::minwindef::{BOOL, BYTE, DWORD, LPARAM, LRESULT, UINT, WPARAM};
use winapi::shared::windef::{HBITMAP, HDC, HWND, POINT, SIZE};
use winapi::um::libloaderapi::GetModuleHandleW;
use winapi::um::wingdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, TextOutW, AC_SRC_ALPHA,
    AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, FF_SWISS, FW_SEMIBOLD,
    OUT_TT_PRECIS, RGB, SRCCOPY, TRANSPARENT,
};
use winapi::um::winuser::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetDC, GetWindowLongPtrW,
    LoadCursorW, RegisterClassExW, ReleaseCapture, ReleaseDC, SetCapture, SetCursor,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, UpdateLayeredWindow, GWLP_USERDATA, HWND_TOPMOST,
    IDC_SIZEALL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA,
    WM_CAPTURECHANGED, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_SETCURSOR,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP, CS_DBLCLKS,
};

const WDA_NONE: DWORD = 0x0000_0000;
const WDA_EXCLUDEFROMCAPTURE: DWORD = 0x0000_0011;

extern "system" {
    fn SetWindowDisplayAffinity(hwnd: HWND, dwAffinity: DWORD) -> BOOL;
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

struct DibSurface {
    mem_dc: HDC,
    bmp: HBITMAP,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl DibSurface {
    fn new() -> Self {
        Self {
            mem_dc: null_mut(),
            bmp: null_mut(),
            bits: null_mut(),
            w: 0,
            h: 0,
        }
    }

    unsafe fn ensure(&mut self, screen_dc: HDC, w: i32, h: i32) -> bool {
        let w = w.max(8);
        let h = h.max(8);
        if self.w == w && self.h == h && !self.mem_dc.is_null() && !self.bmp.is_null() {
            return true;
        }
        self.release();

        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_null() {
            return false;
        }

        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as DWORD;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // top-down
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
        self.bmp = bmp;
        self.bits = bits as *mut u8;
        self.w = w;
        self.h = h;
        true
    }

    unsafe fn release(&mut self) {
        if !self.bmp.is_null() {
            DeleteObject(self.bmp as *mut _);
            self.bmp = null_mut();
        }
        if !self.mem_dc.is_null() {
            DeleteDC(self.mem_dc);
            self.mem_dc = null_mut();
        }
        self.bits = null_mut();
        self.w = 0;
        self.h = 0;
    }

    unsafe fn pixels_mut(&mut self) -> &mut [u8] {
        std::slice::from_raw_parts_mut(self.bits, (self.w * self.h * 4) as usize)
    }

    unsafe fn pixels(&self) -> &[u8] {
        std::slice::from_raw_parts(self.bits, (self.w * self.h * 4) as usize)
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            self.release();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DotRasterKey {
    radius_tenths: i32,
    rgb: [u8; 3],
    style: DotStyle,
}

pub struct NativeOverlay {
    hwnd: HWND,
    visible: bool,
    out_surface: DibSurface,
    cap_surface: DibSurface,
    exclude_capture: bool,
    current_affinity_excluded: bool,
    cached_dot_key: Option<DotRasterKey>,
    cached_dot_half: i32,
    last_dot_pos: Option<(i32, i32)>,
    last_topmost_refresh: Instant,
}

impl NativeOverlay {
    pub fn new(exclude_capture: bool) -> Option<Self> {
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = to_wide("SpotlightNativeLayeredOverlay");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as UINT,
                style: 0,
                lpfnWndProc: Some(overlay_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: null_mut(),
            };
            RegisterClassExW(&wc);

            let title = to_wide("Spotlight Pointer Overlay");
            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW;

            let hwnd = CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                64,
                64,
                null_mut(),
                null_mut(),
                hinstance,
                null_mut(),
            );
            if hwnd.is_null() {
                return None;
            }

            ShowWindow(hwnd, SW_HIDE);

            Some(Self {
                hwnd,
                visible: false,
                out_surface: DibSurface::new(),
                cap_surface: DibSurface::new(),
                exclude_capture,
                current_affinity_excluded: false,
                cached_dot_key: None,
                cached_dot_half: 0,
                last_dot_pos: None,
                last_topmost_refresh: Instant::now(),
            })
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
            self.last_dot_pos = None;
        }
    }

    /// Render on a single specific monitor (clamping Magnifier capture to that monitor).
    pub fn render_on_monitor(
        &mut self,
        mon: &MonitorRect,
        cx: i32,
        cy: i32,
        cfg: &AppConfig,
        dpi_scale: f32,
    ) {
        let scale = dpi_scale.clamp(1.0, 3.0);
        match cfg.mode {
            PointerMode::RedDot => {
                self.render_red_dot(cx, cy, cfg.dot_radius * scale, cfg.dot_color, cfg.dot_style);
            }
            PointerMode::Magnifier => {
                self.cached_dot_key = None;
                self.last_dot_pos = None;
                self.render_magnifier(
                    mon.left,
                    mon.top,
                    mon.right(),
                    mon.bottom(),
                    cx,
                    cy,
                    cfg.magnifier_radius * scale,
                    cfg.magnifier_zoom.clamp(1.2, 5.0),
                );
            }
        }
    }

    /// Render seamlessly across ALL connected displays (`All Displays` mode), using the
    /// union virtual-desktop bounding rect for Magnifier capture so even cross-seam zoom works.
    pub fn render_virtual(
        &mut self,
        monitors: &[MonitorRect],
        cx: i32,
        cy: i32,
        cfg: &AppConfig,
        dpi_scale: f32,
    ) {
        let scale = dpi_scale.clamp(1.0, 3.0);
        match cfg.mode {
            PointerMode::RedDot => {
                self.render_red_dot(cx, cy, cfg.dot_radius * scale, cfg.dot_color, cfg.dot_style);
            }
            PointerMode::Magnifier => {
                self.cached_dot_key = None;
                self.last_dot_pos = None;
                let left = monitors.iter().map(|m| m.left).min().unwrap_or(0);
                let top = monitors.iter().map(|m| m.top).min().unwrap_or(0);
                let right = monitors.iter().map(|m| m.right()).max().unwrap_or(1920);
                let bottom = monitors.iter().map(|m| m.bottom()).max().unwrap_or(1080);
                self.render_magnifier(
                    left,
                    top,
                    right,
                    bottom,
                    cx,
                    cy,
                    cfg.magnifier_radius * scale,
                    cfg.magnifier_zoom.clamp(1.2, 5.0),
                );
            }
        }
    }

    fn render_red_dot(&mut self, cx: i32, cy: i32, r: f32, rgb: [u8; 3], style: DotStyle) {
        let r = r.clamp(6.0, 180.0);
        let key = DotRasterKey {
            radius_tenths: (r * 10.0).round() as i32,
            rgb,
            style,
        };

        // Fast path: if dot appearance AND position haven't changed and it's already visible, skip!
        if self.visible && self.cached_dot_key == Some(key) && self.last_dot_pos == Some((cx, cy)) {
            return;
        }

        let outer_mult = match style {
            DotStyle::SoftLaser => 2.5,
            DotStyle::Solid => 1.15,
            DotStyle::WhiteBorder => 1.30,
        };
        let outer_r = (r * outer_mult).max(r + 6.0);
        let half = (outer_r.ceil() as i32) + 4;
        let size = half * 2;

        unsafe {
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return;
            }

            let need_raster = self.cached_dot_key != Some(key)
                || self.cached_dot_half != half
                || self.out_surface.w != size
                || self.out_surface.h != size;

            if need_raster {
                if !self.out_surface.ensure(screen_dc, size, size) {
                    ReleaseDC(null_mut(), screen_dc);
                    return;
                }

                let center = half as f32 - 0.5;
                let [cr, cg, cb] = rgb;
                let ring_w = (r * 0.16).clamp(2.5, 5.5);
                let outer_r2 = outer_r * outer_r;
                let pixels = self.out_surface.pixels_mut();

                for y in 0..size {
                    let dy = y as f32 - center;
                    let dy2 = dy * dy;
                    for x in 0..size {
                        let dx = x as f32 - center;
                        let d2 = dx * dx + dy2;
                        let off = ((y * size + x) * 4) as usize;

                        if d2 >= outer_r2 {
                            pixels[off] = 0;
                            pixels[off + 1] = 0;
                            pixels[off + 2] = 0;
                            pixels[off + 3] = 0;
                            continue;
                        }

                        let d = d2.sqrt();
                        let (pr, pg, pb, pa) = match style {
                            DotStyle::SoftLaser => {
                                // Pure fuzzy laser spot: saturated color fading smoothly via
                                // Gaussian falloff to 0% alpha (NO white ring, NO white center).
                                let norm = d / r;
                                let core = (-norm * norm * 0.95).exp();
                                let halo = (-norm * norm * 0.28).exp() * 0.35;
                                let edge_fade = (1.0 - (d / outer_r).powi(4)).clamp(0.0, 1.0);
                                let alpha = ((core + halo) * edge_fade).clamp(0.0, 1.0);
                                (cr as f32, cg as f32, cb as f32, alpha)
                            }
                            DotStyle::Solid => {
                                // Clean crisp anti-aliased dot (NO fuzzy glow, NO white border).
                                let alpha = (r + 0.75 - d).clamp(0.0, 1.5) / 1.5;
                                (cr as f32, cg as f32, cb as f32, alpha)
                            }
                            DotStyle::WhiteBorder => {
                                // Crisp solid dot with a clean white outline border (NO fuzzy halo).
                                let inner = r - ring_w * 0.5;
                                let outer = r + ring_w * 0.5;
                                if d <= inner - 0.75 {
                                    (cr as f32, cg as f32, cb as f32, 1.0_f32)
                                } else if d <= inner + 0.75 {
                                    let t = ((d - (inner - 0.75)) / 1.5).clamp(0.0, 1.0);
                                    (
                                        cr as f32 * (1.0 - t) + 255.0 * t,
                                        cg as f32 * (1.0 - t) + 255.0 * t,
                                        cb as f32 * (1.0 - t) + 255.0 * t,
                                        1.0_f32,
                                    )
                                } else if d <= outer - 0.75 {
                                    (255.0_f32, 255.0_f32, 255.0_f32, 1.0_f32)
                                } else {
                                    let alpha = ((outer + 0.75 - d) / 1.5).clamp(0.0, 1.0);
                                    (255.0_f32, 255.0_f32, 255.0_f32, alpha)
                                }
                            }
                        };

                        // Premultiplied BGRA for ULW_ALPHA
                        let a = pa.clamp(0.0, 1.0);
                        pixels[off] = (pb * a).round().clamp(0.0, 255.0) as u8;
                        pixels[off + 1] = (pg * a).round().clamp(0.0, 255.0) as u8;
                        pixels[off + 2] = (pr * a).round().clamp(0.0, 255.0) as u8;
                        pixels[off + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
                    }
                }

                self.cached_dot_key = Some(key);
                self.cached_dot_half = half;
            }

            self.present(screen_dc, cx - half, cy - half, size, size, false);
            self.last_dot_pos = Some((cx, cy));
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_magnifier(
        &mut self,
        clip_left: i32,
        clip_top: i32,
        clip_right: i32,
        clip_bottom: i32,
        cx: i32,
        cy: i32,
        radius: f32,
        zoom: f32,
    ) {
        let r = radius.clamp(60.0, 520.0);
        let shadow_pad = 12;
        let half = (r.ceil() as i32) + shadow_pad;
        let out_size = half * 2;

        let src_half = ((r / zoom).ceil() as i32 + 2).max(16);
        let src_size = src_half * 2;

        unsafe {
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return;
            }
            if !self.cap_surface.ensure(screen_dc, src_size, src_size)
                || !self.out_surface.ensure(screen_dc, out_size, out_size)
            {
                ReleaseDC(null_mut(), screen_dc);
                return;
            }

            // Exclude only the Magnifier window from screen capture so BitBlt never captures
            // its own rim; leave RedDot capturable so it also appears on Teams/Zoom/AirMedia!
            if self.exclude_capture && !self.current_affinity_excluded {
                let _ = SetWindowDisplayAffinity(self.hwnd, WDA_EXCLUDEFROMCAPTURE);
                self.current_affinity_excluded = true;
            }
            // Fill capture buffer with clean dark matte first so out-of-monitor
            // corner overhangs never display stale pixels from prior frames.
            let desired_left = cx - src_half;
            let desired_top = cy - src_half;
            let desired_right = desired_left + src_size;
            let desired_bottom = desired_top + src_size;

            let clipped_left = desired_left.max(clip_left);
            let clipped_top = desired_top.max(clip_top);
            let clipped_right = desired_right.min(clip_right);
            let clipped_bottom = desired_bottom.min(clip_bottom);

            let fully_inside = clipped_left == desired_left
                && clipped_top == desired_top
                && clipped_right == desired_right
                && clipped_bottom == desired_bottom;

            if !fully_inside {
                let cap_px = self.cap_surface.pixels_mut();
                for chunk in cap_px.chunks_exact_mut(4) {
                    chunk[0] = 24;
                    chunk[1] = 20;
                    chunk[2] = 18;
                    chunk[3] = 255;
                }
            }

            let blit_w = (clipped_right - clipped_left).max(0);
            let blit_h = (clipped_bottom - clipped_top).max(0);
            let cap_ok = if blit_w > 0 && blit_h > 0 {
                BitBlt(
                    self.cap_surface.mem_dc,
                    clipped_left - desired_left,
                    clipped_top - desired_top,
                    blit_w,
                    blit_h,
                    screen_dc,
                    clipped_left,
                    clipped_top,
                    SRCCOPY,
                ) != 0
            } else {
                false
            };

            let src_px = self.cap_surface.pixels();
            let out_px = self.out_surface.pixels_mut();
            let center = half as f32 - 0.5;
            let src_center = src_half as f32 - 0.5;
            let inv_zoom = 1.0 / zoom;

            let border_w = 3.5_f32;
            let dark_rim = 2.0_f32;
            let inner_r = r - border_w * 0.5;
            let inner_r2 = inner_r * inner_r;
            let rim_outer = r + border_w * 0.5 + dark_rim;
            let shadow_outer = rim_outer + 8.0;
            let shadow_outer2 = shadow_outer * shadow_outer;
            let max_src = (src_size - 2) as f32;
            let src_stride = (src_size as usize) * 4;

            for y in 0..out_size {
                let dy = y as f32 - center;
                let dy2 = dy * dy;
                let sy = (src_center + dy * inv_zoom).clamp(0.0, max_src);
                let y0 = sy as usize;
                let fy = ((sy - y0 as f32) * 256.0) as u32;
                let ify = 256 - fy;
                let row0 = y0 * src_stride;
                let row1 = row0 + src_stride;
                let out_row = (y as usize) * (out_size as usize) * 4;

                for x in 0..out_size {
                    let dx = x as f32 - center;
                    let d2 = dx * dx + dy2;
                    let off = out_row + (x as usize) * 4;

                    if d2 >= shadow_outer2 {
                        // Fast zero path outside drop shadow (no sqrt!)
                        out_px[off] = 0;
                        out_px[off + 1] = 0;
                        out_px[off + 2] = 0;
                        out_px[off + 3] = 0;
                    } else if d2 <= inner_r2 {
                        // Fast integer-weighted bilinear sample inside lens (no sqrt!)
                        if cap_ok {
                            let sx = (src_center + dx * inv_zoom).clamp(0.0, max_src);
                            let x0 = sx as usize;
                            let fx = ((sx - x0 as f32) * 256.0) as u32;
                            let ifx = 256 - fx;

                            let i00 = row0 + x0 * 4;
                            let i10 = i00 + 4;
                            let i01 = row1 + x0 * 4;
                            let i11 = i01 + 4;

                            let w00 = ifx * ify;
                            let w10 = fx * ify;
                            let w01 = ifx * fy;
                            let w11 = fx * fy;

                            let b = (src_px[i00] as u32 * w00
                                + src_px[i10] as u32 * w10
                                + src_px[i01] as u32 * w01
                                + src_px[i11] as u32 * w11)
                                >> 16;
                            let g = (src_px[i00 + 1] as u32 * w00
                                + src_px[i10 + 1] as u32 * w10
                                + src_px[i01 + 1] as u32 * w01
                                + src_px[i11 + 1] as u32 * w11)
                                >> 16;
                            let rr = (src_px[i00 + 2] as u32 * w00
                                + src_px[i10 + 2] as u32 * w10
                                + src_px[i01 + 2] as u32 * w01
                                + src_px[i11 + 2] as u32 * w11)
                                >> 16;

                            out_px[off] = b as u8;
                            out_px[off + 1] = g as u8;
                            out_px[off + 2] = rr as u8;
                            out_px[off + 3] = 255;
                        } else {
                            out_px[off] = 48;
                            out_px[off + 1] = 36;
                            out_px[off + 2] = 32;
                            out_px[off + 3] = 230;
                        }
                    } else {
                        // Border & drop shadow ring (only ~4% of pixels compute sqrt!)
                        let d = d2.sqrt();
                        if d <= r + border_w * 0.5 {
                            out_px[off] = 255;
                            out_px[off + 1] = 248;
                            out_px[off + 2] = 244;
                            out_px[off + 3] = 255;
                        } else if d <= rim_outer {
                            out_px[off] = 28;
                            out_px[off + 1] = 24;
                            out_px[off + 2] = 22;
                            out_px[off + 3] = 220;
                        } else {
                            let t = ((d - rim_outer) / 8.0).clamp(0.0, 1.0);
                            let a = ((1.0 - t) * (1.0 - t) * 110.0).round() as u8;
                            out_px[off] = 0;
                            out_px[off + 1] = 0;
                            out_px[off + 2] = 0;
                            out_px[off + 3] = a;
                        }
                    }
                }
            }

            self.present(screen_dc, cx - half, cy - half, out_size, out_size, true);
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    unsafe fn present(
        &mut self,
        screen_dc: HDC,
        left: i32,
        top: i32,
        w: i32,
        h: i32,
        exclude_from_capture: bool,
    ) {
        let mut pt_dst = POINT { x: left, y: top };
        let mut sz = SIZE { cx: w, cy: h };
        let mut pt_src = POINT { x: 0, y: 0 };
        let mut blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER,
            BlendFlags: 0,
            SourceConstantAlpha: 255 as BYTE,
            AlphaFormat: AC_SRC_ALPHA,
        };

        let want_excluded = self.exclude_capture && exclude_from_capture;
        if want_excluded != self.current_affinity_excluded {
            let _ = SetWindowDisplayAffinity(
                self.hwnd,
                if want_excluded {
                    WDA_EXCLUDEFROMCAPTURE
                } else {
                    WDA_NONE
                },
            );
            self.current_affinity_excluded = want_excluded;
        }

        let ulw_ok = UpdateLayeredWindow(
            self.hwnd,
            screen_dc,
            &mut pt_dst,
            &mut sz,
            self.out_surface.mem_dc,
            &mut pt_src,
            0,
            &mut blend,
            ULW_ALPHA,
        );
        if ulw_ok == 0 {
            let err = winapi::um::errhandlingapi::GetLastError();
            crate::diag::log(&format!(
                "Overlay UpdateLayeredWindow failed (err={}) at ({},{}) {}x{}",
                err, left, top, w, h
            ));
        }

        if !self.visible {
            crate::diag::log(&format!(
                "Overlay shown: {} at ({},{}) {}x{}",
                if exclude_from_capture { "Magnifier" } else { "LaserDot" },
                left,
                top,
                w,
                h
            ));
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            self.visible = true;
            self.last_topmost_refresh = Instant::now();
        } else if self.last_topmost_refresh.elapsed() >= Duration::from_secs(1) {
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            self.last_topmost_refresh = Instant::now();
        }
    }
}

impl Drop for NativeOverlay {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
                self.hwnd = null_mut();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Always-on-top Digital Clock Overlay (`UpdateLayeredWindow` + `ULW_ALPHA`)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq)]
struct ClockRenderKey {
    text: String,
    font_px: i32,
    transparent_bg: bool,
    rgb: [u8; 3],
    position: ClockPosition,
    custom_pos: Option<(i32, i32)>,
    mon_left: i32,
    mon_top: i32,
    mon_w: i32,
    mon_h: i32,
    desktop_bounds: (i32, i32, i32, i32),
}

struct ClockDragState {
    dragging: bool,
    start_cursor: (i32, i32),
    start_win_pos: (i32, i32),
    cur_win_pos: (i32, i32),
    win_size: (i32, i32),
    /// Clamping bounds (union of all connected displays)
    desktop_bounds: (i32, i32, i32, i32), // left, top, right, bottom
    /// Set to Some((x, y)) when a drag completes so the owner can persist it into AppConfig.
    committed_pos: Option<(i32, i32)>,
    /// Set to true when the user double-clicks the clock overlay (to open Settings).
    double_clicked: bool,
}

impl ClockDragState {
    fn new() -> Self {
        Self {
            dragging: false,
            start_cursor: (0, 0),
            start_win_pos: (0, 0),
            cur_win_pos: (0, 0),
            win_size: (64, 32),
            desktop_bounds: (0, 0, 1920, 1080),
            committed_pos: None,
            double_clicked: false,
        }
    }

    fn clamp_pos(&self, left: i32, top: i32) -> (i32, i32) {
        let (dl, dt, dr, db) = self.desktop_bounds;
        let max_l = (dr - self.win_size.0).max(dl);
        let max_t = (db - self.win_size.1).max(dt);
        (left.clamp(dl, max_l), top.clamp(dt, max_t))
    }
}

unsafe extern "system" fn clock_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ClockDragState;
    if !ptr.is_null() {
        let st = &mut *ptr;
        match msg {
            WM_SETCURSOR => {
                let cur = LoadCursorW(null_mut(), IDC_SIZEALL);
                if !cur.is_null() {
                    SetCursor(cur);
                    return 1;
                }
            }
            WM_LBUTTONDBLCLK => {
                st.dragging = false;
                st.double_clicked = true;
                return 0;
            }
            WM_LBUTTONDOWN => {
                let mut pt = POINT { x: 0, y: 0 };
                if GetCursorPos(&mut pt) != 0 {
                    st.dragging = true;
                    st.start_cursor = (pt.x, pt.y);
                    st.start_win_pos = st.cur_win_pos;
                    SetCapture(hwnd);
                }
                return 0;
            }
            WM_MOUSEMOVE => {
                if st.dragging {
                    let mut pt = POINT { x: 0, y: 0 };
                    if GetCursorPos(&mut pt) != 0 {
                        let raw_l = st.start_win_pos.0 + (pt.x - st.start_cursor.0);
                        let raw_t = st.start_win_pos.1 + (pt.y - st.start_cursor.1);
                        let (cl, ct) = st.clamp_pos(raw_l, raw_t);
                        st.cur_win_pos = (cl, ct);
                        SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            cl,
                            ct,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                    return 0;
                }
            }
            WM_LBUTTONUP => {
                if st.dragging {
                    st.dragging = false;
                    ReleaseCapture();
                    if st.cur_win_pos != st.start_win_pos {
                        st.committed_pos = Some(st.cur_win_pos);
                    }
                }
                return 0;
            }
            WM_CAPTURECHANGED => {
                if st.dragging {
                    st.dragging = false;
                    if st.cur_win_pos != st.start_win_pos {
                        st.committed_pos = Some(st.cur_win_pos);
                    }
                }
                return 0;
            }
            _ => {}
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub struct NativeClockOverlay {
    hwnd: HWND,
    visible: bool,
    mask_surface: DibSurface,
    out_surface: DibSurface,
    drag_state: *mut ClockDragState,
    last_key: Option<ClockRenderKey>,
    last_topmost_refresh: Instant,
}

impl NativeClockOverlay {
    pub fn new() -> Option<Self> {
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_name = to_wide("SpotlightNativeClockOverlay");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as UINT,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(clock_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: null_mut(),
            };
            RegisterClassExW(&wc);

            let title = to_wide("Spotlight Pointer Clock");
            // Notice: intentionally NO WS_EX_TRANSPARENT so you can click & drag the clock!
            // WS_EX_NOACTIVATE ensures dragging the clock NEVER steals focus from PowerPoint.
            let ex_style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;

            let hwnd = CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                64,
                32,
                null_mut(),
                null_mut(),
                hinstance,
                null_mut(),
            );
            if hwnd.is_null() {
                return None;
            }
            let drag_state = Box::into_raw(Box::new(ClockDragState::new()));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, drag_state as isize);
            ShowWindow(hwnd, SW_HIDE);

            Some(Self {
                hwnd,
                visible: false,
                mask_surface: DibSurface::new(),
                out_surface: DibSurface::new(),
                drag_state,
                last_key: None,
                last_topmost_refresh: Instant::now(),
            })
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
            self.last_key = None;
        }
    }

    /// Take any newly dropped `(left, top)` coordinate after the user finishes dragging the clock.
    pub fn take_committed_pos(&mut self) -> Option<(i32, i32)> {
        unsafe { (*self.drag_state).committed_pos.take() }
    }

    /// Returns true once if the user double-clicked the clock overlay.
    pub fn take_double_clicked(&mut self) -> bool {
        unsafe {
            let ds = &mut *self.drag_state;
            let v = ds.double_clicked;
            ds.double_clicked = false;
            v
        }
    }

    pub fn update(
        &mut self,
        mon: &MonitorRect,
        all_monitors: &[MonitorRect],
        cfg: &AppConfig,
        dpi_scale: f32,
    ) {
        if !cfg.clock_enabled {
            self.hide();
            return;
        }

        // Update desktop bounds for drag clamping
        let dl = all_monitors.iter().map(|m| m.left).min().unwrap_or(mon.left);
        let dt = all_monitors.iter().map(|m| m.top).min().unwrap_or(mon.top);
        let dr = all_monitors
            .iter()
            .map(|m| m.right())
            .max()
            .unwrap_or(mon.right());
        let db = all_monitors
            .iter()
            .map(|m| m.bottom())
            .max()
            .unwrap_or(mon.bottom());
        unsafe {
            let ds = &mut *self.drag_state;
            ds.desktop_bounds = (dl, dt, dr, db);
            // Don't fight the user's cursor while actively mid-drag!
            if ds.dragging {
                return;
            }
        }

        let scale = dpi_scale.clamp(1.0, 3.0);
        let font_px = (cfg.clock_size.clamp(16.0, 120.0) * scale).round() as i32;
        let text = format_local_time(cfg.clock_24h, cfg.clock_show_seconds);
        let key = ClockRenderKey {
            text: text.clone(),
            font_px,
            transparent_bg: cfg.clock_transparent_bg,
            rgb: cfg.clock_color,
            position: cfg.clock_position,
            custom_pos: cfg.clock_custom_pos,
            mon_left: mon.left,
            mon_top: mon.top,
            mon_w: mon.width,
            mon_h: mon.height,
            desktop_bounds: (dl, dt, dr, db),
        };

        // Between clock ticks, re-assert HWND_TOPMOST every ~2s so it stays above
        // fullscreen PowerPoint / apps launched later, while using ~0% CPU.
        if self.visible && self.last_key.as_ref() == Some(&key) {
            if self.last_topmost_refresh.elapsed() >= Duration::from_secs(2) {
                unsafe {
                    SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                self.last_topmost_refresh = Instant::now();
            }
            return;
        }

        unsafe {
            let screen_dc = GetDC(null_mut());
            if screen_dc.is_null() {
                return;
            }

            let face = to_wide("Segoe UI");
            let hfont = CreateFontW(
                -font_px,
                0,
                0,
                0,
                FW_SEMIBOLD,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_TT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                (DEFAULT_PITCH | FF_SWISS) as DWORD,
                face.as_ptr(),
            );
            if hfont.is_null() {
                ReleaseDC(null_mut(), screen_dc);
                return;
            }

            // Ensure a scratch surface to measure text accurately
            if !self.mask_surface.ensure(screen_dc, 32, 32) {
                DeleteObject(hfont as *mut _);
                ReleaseDC(null_mut(), screen_dc);
                return;
            }
            let old_font = SelectObject(self.mask_surface.mem_dc, hfont as *mut _);

            let wide_text: Vec<u16> = OsStr::new(&text).encode_wide().collect();
            let mut text_sz: SIZE = zeroed();
            GetTextExtentPoint32W(
                self.mask_surface.mem_dc,
                wide_text.as_ptr(),
                wide_text.len() as i32,
                &mut text_sz,
            );
            SelectObject(self.mask_surface.mem_dc, old_font);

            let pad_x = ((font_px as f32) * 0.42).round().max(10.0) as i32;
            let pad_y = ((font_px as f32) * 0.22).round().max(6.0) as i32;
            let w = (text_sz.cx + pad_x * 2).clamp(48, 1600);
            let h = (text_sz.cy + pad_y * 2).clamp(24, 600);

            if !self.mask_surface.ensure(screen_dc, w, h)
                || !self.out_surface.ensure(screen_dc, w, h)
            {
                DeleteObject(hfont as *mut _);
                ReleaseDC(null_mut(), screen_dc);
                return;
            }

            // 1) Rasterize pure white anti-aliased text on pure black to extract exact AA alpha mask
            self.mask_surface.pixels_mut().fill(0);
            let old_f2 = SelectObject(self.mask_surface.mem_dc, hfont as *mut _);
            SetBkMode(self.mask_surface.mem_dc, TRANSPARENT as i32);
            SetTextColor(self.mask_surface.mem_dc, RGB(255, 255, 255));
            TextOutW(
                self.mask_surface.mem_dc,
                pad_x,
                pad_y,
                wide_text.as_ptr(),
                wide_text.len() as i32,
            );
            SelectObject(self.mask_surface.mem_dc, old_f2);
            DeleteObject(hfont as *mut _);

            // 2) Composite optional rounded pill + soft contrast drop shadow + crisp digits
            let mask_px = self.mask_surface.pixels();
            let out_px = self.out_surface.pixels_mut();
            let [fr, fg, fb] = cfg.clock_color;
            let corner_r = (h as f32 * 0.26).clamp(6.0, 24.0);
            let shadow_off = ((font_px as f32) * 0.05).round().clamp(1.0, 4.0) as i32;
            let stride = (w as usize) * 4;

            let sample_mask = |sx: i32, sy: i32| -> f32 {
                if sx < 0 || sy < 0 || sx >= w || sy >= h {
                    return 0.0;
                }
                let off = (sy as usize) * stride + (sx as usize) * 4;
                mask_px[off + 1] as f32 / 255.0
            };

            for y in 0..h {
                let fy = y as f32 + 0.5;
                for x in 0..w {
                    let fx = x as f32 + 0.5;

                    // Background layer (either translucent rounded pill or 100% transparent)
                    let (mut br, mut bg, mut bb, mut ba) = if !cfg.clock_transparent_bg {
                        let dist = rounded_rect_sdf(fx, fy, w as f32, h as f32, corner_r);
                        let fill_cov = (0.5 - dist).clamp(0.0, 1.0);
                        let border_cov = ((1.0 - (dist + 0.8).abs() / 1.1).clamp(0.0, 1.0)) * fill_cov;
                        let pill_a = fill_cov * 0.78;
                        // Subtle light rim blended over dark charcoal pill
                        let r = 18.0 * (1.0 - border_cov * 0.25) + 235.0 * (border_cov * 0.25);
                        let g = 20.0 * (1.0 - border_cov * 0.25) + 240.0 * (border_cov * 0.25);
                        let b = 26.0 * (1.0 - border_cov * 0.25) + 250.0 * (border_cov * 0.25);
                        (r, g, b, pill_a)
                    } else {
                        (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32)
                    };

                    // Soft dark shadow behind text (keeps digits readable on white & dark slides!)
                    let mut sh = 0.0_f32;
                    for dy in -1..=1 {
                        for dx in -1..=1 {
                            sh += sample_mask(x - shadow_off + dx, y - shadow_off + dy);
                        }
                    }
                    let shadow_strength = if cfg.clock_transparent_bg { 0.72 } else { 0.45 };
                    let sh_a = (sh / 9.0 * shadow_strength).clamp(0.0, 0.85);
                    if sh_a > 0.001 {
                        let out_a = sh_a + ba * (1.0 - sh_a);
                        if out_a > 0.0001 {
                            br = (0.0 * sh_a + br * ba * (1.0 - sh_a)) / out_a;
                            bg = (0.0 * sh_a + bg * ba * (1.0 - sh_a)) / out_a;
                            bb = (0.0 * sh_a + bb * ba * (1.0 - sh_a)) / out_a;
                            ba = out_a;
                        }
                    }

                    // Crisp anti-aliased foreground digits
                    let cov = sample_mask(x, y);
                    if cov > 0.001 {
                        let out_a = cov + ba * (1.0 - cov);
                        if out_a > 0.0001 {
                            br = (fr as f32 * cov + br * ba * (1.0 - cov)) / out_a;
                            bg = (fg as f32 * cov + bg * ba * (1.0 - cov)) / out_a;
                            bb = (fb as f32 * cov + bb * ba * (1.0 - cov)) / out_a;
                            ba = out_a;
                        }
                    }

                    // Premultiplied BGRA for ULW_ALPHA.
                    // In transparent-background mode, keep an invisible alpha=1 hit-test floor
                    // inside the tight clock rect so you can grab and drag the clock even when
                    // clicking between digits!
                    let off = (y as usize) * stride + (x as usize) * 4;
                    let a = ba.clamp(0.0, 1.0);
                    let mut a_byte = (a * 255.0).round().clamp(0.0, 255.0) as u8;
                    if cfg.clock_transparent_bg && a_byte == 0 {
                        a_byte = 1;
                    }
                    out_px[off] = (bb * a).round().clamp(0.0, 255.0) as u8;
                    out_px[off + 1] = (bg * a).round().clamp(0.0, 255.0) as u8;
                    out_px[off + 2] = (br * a).round().clamp(0.0, 255.0) as u8;
                    out_px[off + 3] = a_byte;
                }
            }

            // Compute final screen position: custom dragged position (clamped to attached displays)
            // or preset corner on target clock display.
            let margin = (20.0 * scale).round() as i32;
            let (left, top) = if let Some((cl, ct)) = cfg.clock_custom_pos {
                let ds = &mut *self.drag_state;
                ds.win_size = (w, h);
                ds.clamp_pos(cl, ct)
            } else {
                match cfg.clock_position {
                    ClockPosition::TopRight => {
                        (mon.left + mon.width - w - margin, mon.top + margin)
                    }
                    ClockPosition::TopLeft => (mon.left + margin, mon.top + margin),
                    ClockPosition::BottomRight => (
                        mon.left + mon.width - w - margin,
                        mon.top + mon.height - h - margin,
                    ),
                    ClockPosition::BottomLeft => {
                        (mon.left + margin, mon.top + mon.height - h - margin)
                    }
                }
            };

            {
                let ds = &mut *self.drag_state;
                ds.cur_win_pos = (left, top);
                ds.win_size = (w, h);
            }

            let mut pt_dst = POINT { x: left, y: top };
            let mut sz = SIZE { cx: w, cy: h };
            let mut pt_src = POINT { x: 0, y: 0 };
            let mut blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER,
                BlendFlags: 0,
                SourceConstantAlpha: 255 as BYTE,
                AlphaFormat: AC_SRC_ALPHA,
            };

            UpdateLayeredWindow(
                self.hwnd,
                screen_dc,
                &mut pt_dst,
                &mut sz,
                self.out_surface.mem_dc,
                &mut pt_src,
                0,
                &mut blend,
                ULW_ALPHA,
            );
            ReleaseDC(null_mut(), screen_dc);

            if !self.visible {
                SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                self.visible = true;
            }
            self.last_key = Some(key);
            self.last_topmost_refresh = Instant::now();
        }
    }
}

/// Signed distance to a rounded rectangle `[0..w] x [0..h]` with radius `r`.
/// Negative inside, positive outside.
fn rounded_rect_sdf(x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let hx = w * 0.5 - r;
    let hy = h * 0.5 - r;
    let px = (x - w * 0.5).abs() - hx;
    let py = (y - h * 0.5).abs() - hy;
    let outside = (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt();
    let inside = px.max(py).min(0.0);
    outside + inside - r
}

impl Drop for NativeClockOverlay {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                DestroyWindow(self.hwnd);
                self.hwnd = null_mut();
            }
            if !self.drag_state.is_null() {
                drop(Box::from_raw(self.drag_state));
                self.drag_state = null_mut();
            }
        }
    }
}
