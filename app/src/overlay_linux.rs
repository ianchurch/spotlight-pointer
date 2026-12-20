//! Native Linux per-pixel-alpha click-through overlay using X11/XWayland
//! (`override_redirect` + 32-bit ARGB TrueColor visual + XShape empty input mask).
//!
//! Why this works reliably on Ubuntu GNOME Wayland AND X11:
//! - Runs on its own dedicated thread (just like `overlay_win.rs`), completely
//!   independent of `eframe`/Wayland frame callbacks, so it NEVER freezes when
//!   Settings is minimized or occluded by fullscreen slides.
//! - Uses a compact per-pixel-alpha window sized tightly around the dot or
//!   magnifier (not a fullscreen opaque surface), positioned at exact screen
//!   coordinates across single or multi-monitor setups (including projectors).
//! - Sets an empty `Shape::INPUT` region so mouse clicks pass straight through,
//!   and `override_redirect = 1` so it stays above fullscreen presentations
//!   without ever stealing keyboard/mouse focus.

#![cfg(target_os = "linux")]

use crate::capture::ScreenCapturer;
use crate::config::{format_local_time, AppConfig, ClockPosition, DotStyle, PointerMode};
use crate::platform::MonitorRect;
use std::time::{Duration, Instant};

use ab_glyph::{point, Font, FontVec, GlyphId, PxScale, ScaleFont};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shape::{self, ConnectionExt as ShapeExt};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt,
    CreateGCAux, CreateWindowAux, EventMask, GrabMode, ImageFormat, PropMode, StackMode,
    VisualClass, Visualid, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;
use x11rb::CURRENT_TIME;

#[derive(Clone, Copy, PartialEq, Eq)]
struct DotRasterKey {
    radius_tenths: i32,
    rgb: [u8; 3],
    style: DotStyle,
}

pub struct NativeLinuxOverlay {
    conn: RustConnection,
    win: Window,
    colormap: u32,
    gc: u32,
    visible: bool,
    cur_x: i32,
    cur_y: i32,
    cur_w: u16,
    cur_h: u16,
    pixels: Vec<u8>, // Premultiplied BGRA (X11 depth-32 ZPixmap)
    cached_dot_key: Option<DotRasterKey>,
    last_dot_pos: Option<(i32, i32)>,
    last_raise: Instant,
    capturer: ScreenCapturer,
    captured_for_press: bool,
}

fn find_argb32_visual(conn: &RustConnection, screen_num: usize) -> Option<Visualid> {
    let screen = &conn.setup().roots[screen_num];
    for depth in &screen.allowed_depths {
        if depth.depth == 32 {
            for vt in &depth.visuals {
                if vt.class == VisualClass::TRUE_COLOR {
                    return Some(vt.visual_id);
                }
            }
        }
    }
    None
}

impl NativeLinuxOverlay {
    pub fn new() -> Option<Self> {
        let (conn, screen_num) = match x11rb::connect(None) {
            Ok(c) => c,
            Err(err) => {
                crate::diag::log(&format!(
                    "NativeLinuxOverlay: X11/XWayland connect failed: {}",
                    err
                ));
                return None;
            }
        };

        let visual = match find_argb32_visual(&conn, screen_num) {
            Some(v) => v,
            None => {
                crate::diag::log("NativeLinuxOverlay: no 32-bit ARGB TrueColor visual available");
                return None;
            }
        };

        let root = conn.setup().roots[screen_num].root;
        let colormap = conn.generate_id().ok()?;
        let win = conn.generate_id().ok()?;
        let gc = conn.generate_id().ok()?;

        if conn
            .create_colormap(ColormapAlloc::NONE, colormap, root, visual)
            .is_err()
        {
            return None;
        }

        let aux = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .override_redirect(1)
            .colormap(colormap)
            .event_mask(EventMask::EXPOSURE);

        if conn
            .create_window(
                32,
                win,
                root,
                0,
                0,
                64,
                64,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &aux,
            )
            .is_err()
        {
            let _ = conn.free_colormap(colormap);
            return None;
        }

        // Set helpful EWMH hints (non-fatal if unsupported)
        if let (Ok(wt_atom), Ok(dock_atom), Ok(atom_type)) = (
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE")
                .and_then(|c| c.reply().map_err(|_| x11rb::errors::ConnectionError::UnknownError)),
            conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE_DOCK")
                .and_then(|c| c.reply().map_err(|_| x11rb::errors::ConnectionError::UnknownError)),
            conn.intern_atom(false, b"ATOM")
                .and_then(|c| c.reply().map_err(|_| x11rb::errors::ConnectionError::UnknownError)),
        ) {
            let _ = conn.change_property32(
                PropMode::REPLACE,
                win,
                wt_atom.atom,
                atom_type.atom,
                &[dock_atom.atom],
            );
        }

        // Make window 100% click-through using XShape empty INPUT region
        let _ = conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            ClipOrdering::UNSORTED,
            win,
            0,
            0,
            &[],
        );

        let gc_aux = CreateGCAux::new().graphics_exposures(0);
        if conn.create_gc(gc, win, &gc_aux).is_err() {
            let _ = conn.destroy_window(win);
            let _ = conn.free_colormap(colormap);
            return None;
        }

        // Ensure background stays none after initial creation to avoid flicker
        let _ = conn.change_window_attributes(win, &ChangeWindowAttributesAux::new());
        let _ = conn.flush();

        crate::diag::log("NativeLinuxOverlay: initialized 32-bit ARGB click-through overlay");

        Some(Self {
            conn,
            win,
            colormap,
            gc,
            visible: false,
            cur_x: 0,
            cur_y: 0,
            cur_w: 64,
            cur_h: 64,
            pixels: Vec::new(),
            cached_dot_key: None,
            last_dot_pos: None,
            last_raise: Instant::now(),
            capturer: ScreenCapturer::new(),
            captured_for_press: false,
        })
    }

    pub fn hide(&mut self) {
        if self.visible {
            let _ = self.conn.unmap_window(self.win);
            let _ = self.conn.flush();
            self.visible = false;
            self.last_dot_pos = None;
        }
        if self.captured_for_press {
            self.capturer.on_release();
            self.captured_for_press = false;
        }
        self.drain_events(false);
    }

    /// Drain pending X11 events; if an Expose arrives while visible, re-upload our cached pixels.
    fn drain_events(&mut self, allow_redraw: bool) {
        let mut need_redraw = false;
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            if matches!(ev, x11rb::protocol::Event::Expose(_)) {
                need_redraw = true;
            }
        }
        if allow_redraw && need_redraw && self.visible && !self.pixels.is_empty() {
            self.upload_pixels(self.cur_w, self.cur_h);
            let _ = self.conn.flush();
        }
    }

    /// Upload premultiplied BGRA pixel buffer in safe horizontal strips so large
    /// overlays never exceed the X11 server's `maximum_request_bytes`.
    fn upload_pixels(&self, w: u16, h: u16) {
        if w == 0 || h == 0 {
            return;
        }
        let row_bytes = (w as usize) * 4;
        if self.pixels.len() < row_bytes * (h as usize) {
            return;
        }
        // Keep each PutImage chunk well below X11 max request size (leave headroom for header)
        let max_bytes = self
            .conn
            .maximum_request_bytes()
            .saturating_sub(256)
            .clamp(4096, 256 * 1024);
        let rows_per_chunk = (max_bytes / row_bytes.max(1)).max(1) as u16;

        let mut y: u16 = 0;
        while y < h {
            let chunk_h = (h - y).min(rows_per_chunk);
            let start = (y as usize) * row_bytes;
            let end = start + (chunk_h as usize) * row_bytes;
            let _ = self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.win,
                self.gc,
                w,
                chunk_h,
                0,
                y as i16,
                0,
                32,
                &self.pixels[start..end],
            );
            y += chunk_h;
        }
    }

    fn position_and_show(&mut self, x: i32, y: i32, w: u16, h: u16, upload: bool) {
        let resized = !self.visible || self.cur_w != w || self.cur_h != h;
        let moved = !self.visible || self.cur_x != x || self.cur_y != y;
        let should_raise = !self.visible || self.last_raise.elapsed() >= Duration::from_secs(1);

        if resized || moved || should_raise {
            let mut aux = ConfigureWindowAux::new();
            if moved {
                aux = aux.x(x).y(y);
            }
            if resized {
                aux = aux.width(w as u32).height(h as u32);
            }
            if should_raise {
                aux = aux.stack_mode(StackMode::ABOVE);
                self.last_raise = Instant::now();
            }
            let _ = self.conn.configure_window(self.win, &aux);
            self.cur_x = x;
            self.cur_y = y;
            self.cur_w = w;
            self.cur_h = h;
        }

        if !self.visible {
            let _ = self.conn.map_window(self.win);
            self.visible = true;
            // Re-assert empty input shape on map in case compositor reset it
            let _ = self.conn.shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                self.win,
                0,
                0,
                &[],
            );
            self.upload_pixels(w, h);
        } else if upload || resized {
            self.upload_pixels(w, h);
        }

        let _ = self.conn.flush();
        self.drain_events(true);
    }

    pub fn render(
        &mut self,
        mode: PointerMode,
        mon: &MonitorRect,
        cx: i32,
        cy: i32,
        cfg: &AppConfig,
    ) {
        // On Wayland Mutter logical coordinates match XWayland screen coords at 1:1 logical units
        let scale = if crate::platform::is_wayland() {
            1.0
        } else {
            (mon.dpi_scale as f32 / 100.0).clamp(1.0, 3.0)
        };
        match mode {
            PointerMode::RedDot => {
                if self.captured_for_press {
                    self.capturer.on_release();
                    self.captured_for_press = false;
                }
                self.render_red_dot(
                    cx,
                    cy,
                    cfg.dot_radius * scale,
                    cfg.dot_color,
                    cfg.dot_style,
                );
            }
            PointerMode::Magnifier => {
                self.cached_dot_key = None;
                self.last_dot_pos = None;
                if !self.captured_for_press {
                    // Hide overlay momentarily before grabbing X11 snapshot so we never self-capture
                    if self.visible {
                        let _ = self.conn.unmap_window(self.win);
                        let _ = self.conn.flush();
                        self.visible = false;
                    }
                    self.capturer.on_press(mon.clone());
                    self.captured_for_press = true;
                }
                self.render_magnifier(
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

        if self.visible && self.cached_dot_key == Some(key) && self.last_dot_pos == Some((cx, cy)) {
            self.drain_events(true);
            return;
        }

        let outer_mult = match style {
            DotStyle::SoftLaser => 2.5,
            DotStyle::Solid => 1.15,
            DotStyle::WhiteBorder => 1.30,
        };
        let outer_r = (r * outer_mult).max(r + 6.0);
        let half = (outer_r.ceil() as i32) + 4;
        let size = (half * 2).clamp(16, 1024);

        let need_raster = self.cached_dot_key != Some(key)
            || self.pixels.len() != (size * size * 4) as usize;

        if need_raster {
            self.pixels.resize((size * size * 4) as usize, 0);
            let center = half as f32 - 0.5;
            let [cr, cg, cb] = rgb;
            let ring_w = (r * 0.16).clamp(2.5, 5.5);
            let outer_r2 = outer_r * outer_r;

            for y in 0..size {
                let dy = y as f32 - center;
                let dy2 = dy * dy;
                for x in 0..size {
                    let dx = x as f32 - center;
                    let d2 = dx * dx + dy2;
                    let off = ((y * size + x) * 4) as usize;

                    if d2 >= outer_r2 {
                        self.pixels[off] = 0;
                        self.pixels[off + 1] = 0;
                        self.pixels[off + 2] = 0;
                        self.pixels[off + 3] = 0;
                        continue;
                    }

                    let d = d2.sqrt();
                    let (pr, pg, pb, pa) = match style {
                        DotStyle::SoftLaser => {
                            let norm = d / r;
                            let core = (-norm * norm * 0.95).exp();
                            let halo = (-norm * norm * 0.28).exp() * 0.35;
                            let edge_fade = (1.0 - (d / outer_r).powi(4)).clamp(0.0, 1.0);
                            let alpha = ((core + halo) * edge_fade).clamp(0.0, 1.0);
                            (cr as f32, cg as f32, cb as f32, alpha)
                        }
                        DotStyle::Solid => {
                            let alpha = (r + 0.75 - d).clamp(0.0, 1.5) / 1.5;
                            (cr as f32, cg as f32, cb as f32, alpha)
                        }
                        DotStyle::WhiteBorder => {
                            let inner = r - ring_w * 0.5;
                            let outer = r + ring_w * 0.5;
                            if d <= inner - 0.75 {
                                (cr as f32, cg as f32, cb as f32, 1.0_f32)
                            } else if d <= inner + 0.75 {
                                let t = (d - (inner - 0.75)) / 1.5;
                                (
                                    cr as f32 + (255.0 - cr as f32) * t,
                                    cg as f32 + (255.0 - cg as f32) * t,
                                    cb as f32 + (255.0 - cb as f32) * t,
                                    1.0_f32,
                                )
                            } else if d <= outer - 0.75 {
                                (255.0, 255.0, 255.0, 1.0_f32)
                            } else if d <= outer + 0.75 {
                                let a = (outer + 0.75 - d).clamp(0.0, 1.5) / 1.5;
                                (255.0, 255.0, 255.0, a)
                            } else {
                                (0.0, 0.0, 0.0, 0.0)
                            }
                        }
                    };

                    let a = (pa * 255.0).round().clamp(0.0, 255.0) as u8;
                    let af = a as f32 / 255.0;
                    // Premultiplied BGRA for X11 depth-32 TrueColor
                    self.pixels[off] = (pb * af).round().clamp(0.0, 255.0) as u8;
                    self.pixels[off + 1] = (pg * af).round().clamp(0.0, 255.0) as u8;
                    self.pixels[off + 2] = (pr * af).round().clamp(0.0, 255.0) as u8;
                    self.pixels[off + 3] = a;
                }
            }
            self.cached_dot_key = Some(key);
        }

        self.last_dot_pos = Some((cx, cy));
        self.position_and_show(cx - half, cy - half, size as u16, size as u16, need_raster);
    }

    fn render_magnifier(&mut self, cx: i32, cy: i32, radius: f32, zoom: f32) {
        let r = radius.clamp(48.0, 420.0);
        let pad = 10;
        let half = (r.ceil() as i32) + pad;
        let size = (half * 2).clamp(64, 1024);
        let center = half as f32 - 0.5;

        let src_half = (r / zoom).ceil().max(16.0) as i32;
        let cap = self.capturer.capture_region(
            cx - src_half,
            cy - src_half,
            (src_half * 2) as u32,
            (src_half * 2) as u32,
        );

        self.pixels.resize((size * size * 4) as usize, 0);
        let ring_inner = r - 2.0;
        let ring_outer = r + 2.5;
        let shadow_outer = r + 7.5;
        let shadow_outer2 = shadow_outer * shadow_outer;

        for y in 0..size {
            let dy = y as f32 - center;
            let dy2 = dy * dy;
            for x in 0..size {
                let dx = x as f32 - center;
                let d2 = dx * dx + dy2;
                let off = ((y * size + x) * 4) as usize;

                if d2 >= shadow_outer2 {
                    self.pixels[off] = 0;
                    self.pixels[off + 1] = 0;
                    self.pixels[off + 2] = 0;
                    self.pixels[off + 3] = 0;
                    continue;
                }

                let d = d2.sqrt();
                let (pr, pg, pb, pa) = if d <= ring_inner {
                    if let Some(img) = &cap {
                        let [cw, ch] = img.size;
                        // Smooth bilinear interpolation for razor-sharp zoomed text & slides
                        let fx =
                            (0.5 + dx / (2.0 * r)).clamp(0.0, 1.0) * (cw.saturating_sub(1)) as f32;
                        let fy =
                            (0.5 + dy / (2.0 * r)).clamp(0.0, 1.0) * (ch.saturating_sub(1)) as f32;
                        let x0 = (fx.floor() as usize).min(cw.saturating_sub(1));
                        let y0 = (fy.floor() as usize).min(ch.saturating_sub(1));
                        let x1 = (x0 + 1).min(cw.saturating_sub(1));
                        let y1 = (y0 + 1).min(ch.saturating_sub(1));
                        let tx = fx - x0 as f32;
                        let ty = fy - y0 as f32;
                        let c00 = img.pixels[y0 * cw + x0];
                        let c10 = img.pixels[y0 * cw + x1];
                        let c01 = img.pixels[y1 * cw + x0];
                        let c11 = img.pixels[y1 * cw + x1];
                        let w00 = (1.0 - tx) * (1.0 - ty);
                        let w10 = tx * (1.0 - ty);
                        let w01 = (1.0 - tx) * ty;
                        let w11 = tx * ty;
                        let rr = c00.r() as f32 * w00
                            + c10.r() as f32 * w10
                            + c01.r() as f32 * w01
                            + c11.r() as f32 * w11;
                        let gg = c00.g() as f32 * w00
                            + c10.g() as f32 * w10
                            + c01.g() as f32 * w01
                            + c11.g() as f32 * w11;
                        let bb = c00.b() as f32 * w00
                            + c10.b() as f32 * w10
                            + c01.b() as f32 * w01
                            + c11.b() as f32 * w11;
                        (rr, gg, bb, 1.0_f32)
                    } else {
                        // Graceful spotlight highlight lens while awaiting Wayland ScreenCast approval
                        (255.0_f32, 255.0_f32, 255.0_f32, 0.14_f32)
                    }
                } else if d <= ring_outer {
                    // Crisp white border ring
                    (245.0_f32, 248.0_f32, 255.0_f32, 0.98_f32)
                } else {
                    // Subtle soft drop-shadow outside the ring for contrast on white slides
                    let t = ((shadow_outer - d) / (shadow_outer - ring_outer)).clamp(0.0, 1.0);
                    (10.0_f32, 12.0_f32, 18.0_f32, t * t * 0.45)
                };

                let a = (pa * 255.0).round().clamp(0.0, 255.0) as u8;
                let af = a as f32 / 255.0;
                self.pixels[off] = (pb * af).round().clamp(0.0, 255.0) as u8;
                self.pixels[off + 1] = (pg * af).round().clamp(0.0, 255.0) as u8;
                self.pixels[off + 2] = (pr * af).round().clamp(0.0, 255.0) as u8;
                self.pixels[off + 3] = a;
            }
        }

        self.position_and_show(cx - half, cy - half, size as u16, size as u16, true);
    }
}

impl Drop for NativeLinuxOverlay {
    fn drop(&mut self) {
        let _ = self.conn.unmap_window(self.win);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.free_colormap(self.colormap);
        let _ = self.conn.flush();
    }
}

// ---------------------------------------------------------------------------
// Native Linux 32-bit ARGB Draggable Always-on-Top Digital Clock Overlay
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

fn load_system_clock_font() -> Option<FontVec> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(out) = std::process::Command::new("fc-match")
        .args(["sans-serif:bold", "-f", "%{file}\n"])
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                candidates.push(p);
            }
        }
    }
    for fallback in [
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
        "/usr/share/fonts/truetype/freefont/FreeSansBold.ttf",
    ] {
        candidates.push(fallback.to_string());
    }
    for path in candidates {
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(font) = FontVec::try_from_vec(bytes) {
                return Some(font);
            }
        }
    }
    None
}

/// Porter-Duff SRC_OVER composite of straight `(sr, sg, sb, sa)` onto premultiplied BGRA pixel.
#[inline]
fn blend_over_premul_bgra(dst: &mut [u8], sr: f32, sg: f32, sb: f32, sa: f32) {
    let sa = sa.clamp(0.0, 1.0);
    if sa <= 0.001 {
        return;
    }
    let inv = 1.0 - sa;
    let db = dst[0] as f32;
    let dg = dst[1] as f32;
    let dr = dst[2] as f32;
    let da = dst[3] as f32 / 255.0;

    let out_a = (sa + da * inv).clamp(0.0, 1.0);
    let out_r = (sr * sa + dr * inv).clamp(0.0, 255.0);
    let out_g = (sg * sa + dg * inv).clamp(0.0, 255.0);
    let out_b = (sb * sa + db * inv).clamp(0.0, 255.0);

    dst[0] = out_b.round() as u8;
    dst[1] = out_g.round() as u8;
    dst[2] = out_r.round() as u8;
    dst[3] = (out_a * 255.0).round() as u8;
}

pub struct NativeLinuxClockOverlay {
    conn: RustConnection,
    win: Window,
    colormap: u32,
    gc: u32,
    font: FontVec,
    visible: bool,
    cur_x: i32,
    cur_y: i32,
    cur_w: u16,
    cur_h: u16,
    pixels: Vec<u8>,
    last_key: Option<ClockRenderKey>,
    last_raise: Instant,
    desktop_bounds: (i32, i32, i32, i32),
    dragging: bool,
    drag_moved: bool,
    drag_offset: (i32, i32),
    last_click_at: Option<Instant>,
    committed_pos: Option<(i32, i32)>,
    double_clicked: bool,
}

impl NativeLinuxClockOverlay {
    pub fn new() -> Option<Self> {
        let font = match load_system_clock_font() {
            Some(f) => f,
            None => {
                crate::diag::log("NativeLinuxClockOverlay: no system TrueType bold font found");
                return None;
            }
        };
        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let visual = find_argb32_visual(&conn, screen_num)?;
        let root = conn.setup().roots[screen_num].root;
        let colormap = conn.generate_id().ok()?;
        let win = conn.generate_id().ok()?;
        let gc = conn.generate_id().ok()?;

        if conn
            .create_colormap(ColormapAlloc::NONE, colormap, root, visual)
            .is_err()
        {
            return None;
        }

        // Notice: NO empty XShape input region so you can click, drag, and double-click the clock!
        // override_redirect = 1 keeps it above fullscreen slides without stealing focus.
        let aux = CreateWindowAux::new()
            .background_pixel(0)
            .border_pixel(0)
            .override_redirect(1)
            .colormap(colormap)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION,
            );

        if conn
            .create_window(
                32,
                win,
                root,
                0,
                0,
                160,
                64,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &aux,
            )
            .is_err()
        {
            let _ = conn.free_colormap(colormap);
            return None;
        }

        let gc_aux = CreateGCAux::new().graphics_exposures(0);
        if conn.create_gc(gc, win, &gc_aux).is_err() {
            let _ = conn.destroy_window(win);
            let _ = conn.free_colormap(colormap);
            return None;
        }

        let _ = conn.flush();
        crate::diag::log("NativeLinuxClockOverlay: initialized draggable 32-bit ARGB clock");

        Some(Self {
            conn,
            win,
            colormap,
            gc,
            font,
            visible: false,
            cur_x: 0,
            cur_y: 0,
            cur_w: 160,
            cur_h: 64,
            pixels: Vec::new(),
            last_key: None,
            last_raise: Instant::now(),
            desktop_bounds: (0, 0, 1920, 1080),
            dragging: false,
            drag_moved: false,
            drag_offset: (0, 0),
            last_click_at: None,
            committed_pos: None,
            double_clicked: false,
        })
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn take_committed_pos(&mut self) -> Option<(i32, i32)> {
        self.committed_pos.take()
    }

    pub fn take_double_clicked(&mut self) -> bool {
        let v = self.double_clicked;
        self.double_clicked = false;
        v
    }

    pub fn hide(&mut self) {
        if self.dragging {
            let _ = self.conn.ungrab_pointer(CURRENT_TIME);
            self.dragging = false;
        }
        if self.visible {
            let _ = self.conn.unmap_window(self.win);
            let _ = self.conn.flush();
            self.visible = false;
            self.last_key = None;
        }
        self.poll_events();
    }

    fn upload_pixels(&self, w: u16, h: u16) {
        if w == 0 || h == 0 {
            return;
        }
        let row_bytes = (w as usize) * 4;
        if self.pixels.len() < row_bytes * (h as usize) {
            return;
        }
        let max_bytes = self
            .conn
            .maximum_request_bytes()
            .saturating_sub(256)
            .clamp(4096, 256 * 1024);
        let rows_per_chunk = (max_bytes / row_bytes.max(1)).max(1) as u16;

        let mut y: u16 = 0;
        while y < h {
            let chunk_h = (h - y).min(rows_per_chunk);
            let start = (y as usize) * row_bytes;
            let end = start + (chunk_h as usize) * row_bytes;
            let _ = self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.win,
                self.gc,
                w,
                chunk_h,
                0,
                y as i16,
                0,
                32,
                &self.pixels[start..end],
            );
            y += chunk_h;
        }
    }

    pub fn poll_events(&mut self) {
        let mut need_redraw = false;
        let mut moved_now = false;

        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            match ev {
                x11rb::protocol::Event::Expose(_) => {
                    need_redraw = true;
                }
                x11rb::protocol::Event::ButtonPress(bp) if bp.detail == 1 => {
                    let now = Instant::now();
                    let is_dbl = self
                        .last_click_at
                        .map(|t| now.duration_since(t) <= Duration::from_millis(400))
                        .unwrap_or(false);
                    if is_dbl {
                        self.last_click_at = None;
                        self.double_clicked = true;
                    } else {
                        self.last_click_at = Some(now);
                        self.dragging = true;
                        self.drag_moved = false;
                        self.drag_offset = (bp.root_x as i32 - self.cur_x, bp.root_y as i32 - self.cur_y);
                        let _ = self.conn.grab_pointer(
                            false,
                            self.win,
                            EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                            GrabMode::ASYNC,
                            GrabMode::ASYNC,
                            x11rb::NONE,
                            x11rb::NONE,
                            CURRENT_TIME,
                        );
                    }
                }
                x11rb::protocol::Event::MotionNotify(mn) if self.dragging => {
                    let (dl, dt, dr, db) = self.desktop_bounds;
                    let w = self.cur_w as i32;
                    let h = self.cur_h as i32;
                    let nx = (mn.root_x as i32 - self.drag_offset.0).clamp(dl, (dr - w).max(dl));
                    let ny = (mn.root_y as i32 - self.drag_offset.1).clamp(dt, (db - h).max(dt));
                    if (nx - self.cur_x).abs() > 0 || (ny - self.cur_y).abs() > 0 {
                        self.cur_x = nx;
                        self.cur_y = ny;
                        self.drag_moved = true;
                        moved_now = true;
                    }
                }
                x11rb::protocol::Event::ButtonRelease(br) if br.detail == 1 && self.dragging => {
                    let _ = self.conn.ungrab_pointer(CURRENT_TIME);
                    self.dragging = false;
                    if self.drag_moved {
                        self.committed_pos = Some((self.cur_x, self.cur_y));
                    }
                    let _ = self.conn.flush();
                }
                _ => {}
            }
        }

        if moved_now && self.visible {
            let aux = ConfigureWindowAux::new()
                .x(self.cur_x)
                .y(self.cur_y)
                .stack_mode(StackMode::ABOVE);
            let _ = self.conn.configure_window(self.win, &aux);
            let _ = self.conn.flush();
        }
        if need_redraw && self.visible && !self.pixels.is_empty() {
            self.upload_pixels(self.cur_w, self.cur_h);
            let _ = self.conn.flush();
        }
    }

    pub fn update(&mut self, mon: &MonitorRect, all_monitors: &[MonitorRect], cfg: &AppConfig) {
        self.poll_events();

        if !cfg.clock_enabled {
            self.hide();
            return;
        }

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
        self.desktop_bounds = (dl, dt, dr, db);

        // Do not overwrite window position while the user is actively dragging the clock!
        if self.dragging {
            return;
        }

        let scale = if crate::platform::is_wayland() {
            1.0
        } else {
            (mon.dpi_scale as f32 / 100.0).clamp(1.0, 3.0)
        };
        let font_px = (cfg.clock_size.clamp(18.0, 240.0) * scale).round() as i32;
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

        if self.visible && self.last_key.as_ref() == Some(&key) {
            if self.last_raise.elapsed() >= Duration::from_secs(2) {
                let _ = self
                    .conn
                    .configure_window(self.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
                let _ = self.conn.flush();
                self.last_raise = Instant::now();
            }
            return;
        }

        // Layout glyphs using ab_glyph
        let px_scale = PxScale::from(font_px as f32);
        let scaled = self.font.as_scaled(px_scale);
        let ascent = scaled.ascent();
        let descent = scaled.descent();

        let mut glyphs = Vec::with_capacity(text.len());
        let mut caret_x = 0.0_f32;
        let mut prev_gid: Option<GlyphId> = None;
        for ch in text.chars() {
            let gid = self.font.glyph_id(ch);
            if let Some(prev) = prev_gid {
                caret_x += scaled.kern(prev, gid);
            }
            glyphs.push(gid.with_scale_and_position(px_scale, point(caret_x, ascent)));
            caret_x += scaled.h_advance(gid);
            prev_gid = Some(gid);
        }

        let pad_x = (font_px as f32 * 0.36).round().max(10.0);
        let pad_y = (font_px as f32 * 0.22).round().max(6.0);
        let shadow_off = (font_px as f32 * 0.045).clamp(1.0, 4.0);
        let max_w = (mon.width - 16).max(160);
        let max_h = (mon.height - 16).max(64);
        let w = ((caret_x + pad_x * 2.0 + shadow_off).ceil() as i32).clamp(64, max_w) as u16;
        let h = (((ascent - descent) + pad_y * 2.0 + shadow_off).ceil() as i32).clamp(32, max_h)
            as u16;

        let wi = w as usize;
        let hi = h as usize;
        self.pixels.clear();
        self.pixels.resize(wi * hi * 4, 0);

        // Optional translucent rounded pill background
        if !cfg.clock_transparent_bg {
            let corner_r = (hi as f32 * 0.24).clamp(6.0, 28.0);
            let half_w = wi as f32 * 0.5;
            let half_h = hi as f32 * 0.5;
            let bx = half_w - corner_r - 1.0;
            let by = half_h - corner_r - 1.0;
            for py in 0..hi {
                let y = (py as f32 + 0.5 - half_h).abs();
                for px in 0..wi {
                    let x = (px as f32 + 0.5 - half_w).abs();
                    let qx = (x - bx).max(0.0);
                    let qy = (y - by).max(0.0);
                    let sdf = (qx * qx + qy * qy).sqrt() + (x - bx).max(y - by).min(0.0) - corner_r;
                    if sdf <= 1.0 {
                        let cov = (0.5 - sdf).clamp(0.0, 1.0);
                        let off = (py * wi + px) * 4;
                        // Background fill
                        blend_over_premul_bgra(
                            &mut self.pixels[off..off + 4],
                            18.0,
                            20.0,
                            26.0,
                            0.80 * cov,
                        );
                        // Crisp subtle border around perimeter
                        if sdf >= -1.8 {
                            let bcov = ((1.8 + sdf).min(0.5 - sdf)).clamp(0.0, 1.0);
                            blend_over_premul_bgra(
                                &mut self.pixels[off..off + 4],
                                240.0,
                                244.0,
                                250.0,
                                0.24 * bcov,
                            );
                        }
                    }
                }
            }
        }

        // Rasterize drop shadow + foreground text centered inside pill
        let text_x0 = ((wi as f32 - caret_x) * 0.5).max(pad_x * 0.5);
        let text_y0 = ((hi as f32 - (ascent - descent)) * 0.5).max(pad_y * 0.5);
        let [cr, cg, cb] = cfg.clock_color;

        for (dx_off, dy_off, r_col, g_col, b_col, alpha_mul) in [
            (shadow_off, shadow_off, 0.0_f32, 0.0_f32, 0.0_f32, 0.72_f32),
            (0.0, 0.0, cr as f32, cg as f32, cb as f32, 1.0_f32),
        ] {
            for g in &glyphs {
                let mut shifted = g.clone();
                shifted.position.x += text_x0 + dx_off;
                shifted.position.y += text_y0 + dy_off;
                if let Some(outlined) = self.font.outline_glyph(shifted) {
                    let bounds = outlined.px_bounds();
                    let ox = bounds.min.x.floor() as i32;
                    let oy = bounds.min.y.floor() as i32;
                    outlined.draw(|gx, gy, cov| {
                        let px = ox + gx as i32;
                        let py = oy + gy as i32;
                        if px >= 0 && px < wi as i32 && py >= 0 && py < hi as i32 {
                            let off = (py as usize * wi + px as usize) * 4;
                            blend_over_premul_bgra(
                                &mut self.pixels[off..off + 4],
                                r_col,
                                g_col,
                                b_col,
                                cov * alpha_mul,
                            );
                        }
                    });
                }
            }
        }

        // Compute target (x, y)
        let margin = 20;
        let (x, y) = if let Some((cx, cy)) = cfg.clock_custom_pos {
            (
                cx.clamp(dl, (dr - w as i32).max(dl)),
                cy.clamp(dt, (db - h as i32).max(dt)),
            )
        } else {
            match cfg.clock_position {
                ClockPosition::TopRight => (mon.left + mon.width - w as i32 - margin, mon.top + margin),
                ClockPosition::TopLeft => (mon.left + margin, mon.top + margin),
                ClockPosition::BottomRight => (
                    mon.left + mon.width - w as i32 - margin,
                    mon.top + mon.height - h as i32 - margin,
                ),
                ClockPosition::BottomLeft => (mon.left + margin, mon.top + mon.height - h as i32 - margin),
            }
        };

        let resized = !self.visible || self.cur_w != w || self.cur_h != h;
        let moved = !self.visible || self.cur_x != x || self.cur_y != y;
        if resized || moved {
            let mut aux = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
            if moved {
                aux = aux.x(x).y(y);
            }
            if resized {
                aux = aux.width(w as u32).height(h as u32);
            }
            let _ = self.conn.configure_window(self.win, &aux);
            self.cur_x = x;
            self.cur_y = y;
            self.cur_w = w;
            self.cur_h = h;
            self.last_raise = Instant::now();
        }
        if !self.visible {
            let _ = self.conn.map_window(self.win);
            self.visible = true;
        }
        self.upload_pixels(w, h);
        let _ = self.conn.flush();
        self.last_key = Some(key);
    }
}

impl Drop for NativeLinuxClockOverlay {
    fn drop(&mut self) {
        if self.dragging {
            let _ = self.conn.ungrab_pointer(CURRENT_TIME);
        }
        let _ = self.conn.unmap_window(self.win);
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.free_colormap(self.colormap);
        let _ = self.conn.flush();
    }
}
