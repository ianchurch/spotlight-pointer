#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Spotlight Pointer — reliable cross-platform Laser Dot, Magnifier & Clock overlay
//! for Logitech Spotlight (Bluetooth LE & USB receiver) on Windows and Ubuntu.

#[cfg(not(windows))]
mod capture;
mod config;
mod diag;
mod hidpp;
#[cfg(target_os = "linux")]
mod overlay_linux;
#[cfg(windows)]
mod overlay_win;
mod platform;
mod state;

use config::{
    AppConfig, ClockPosition, DotStyle, PointerMode, CLOCK_MONITOR_SAME_AS_POINTER,
    POINTER_TARGET_ALL_DISPLAYS,
};
use state::SharedApp;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SETTINGS_TITLE: &str = "Spotlight Pointer Settings";

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Pointer,
    Clock,
    Remote,
}

struct SpotlightSettingsApp {
    app: Arc<SharedApp>,
    active_tab: SettingsTab,
    competing_logi: Vec<(u32, String)>,
    last_logi_check: Instant,

    settings_visible: bool,
    last_sent_visible: Option<bool>,
    quitting: bool,

    #[cfg(not(windows))]
    capturer: capture::ScreenCapturer,
    #[cfg(not(windows))]
    magnifier_tex: Option<egui::TextureHandle>,
    #[cfg(not(windows))]
    was_visible: bool,
    #[cfg(not(windows))]
    captured_for_press: bool,
    #[cfg(not(windows))]
    linux_clock_last_pos: Option<(i32, i32)>,
    #[cfg(not(windows))]
    last_config_save: Instant,

    screenshot_path: Option<String>,
    screenshot_requested: bool,
    screenshot_saved: bool,
    frames_drawn: u32,
}

impl SpotlightSettingsApp {
    fn new(
        app: Arc<SharedApp>,
        screenshot_path: Option<String>,
        start_with_panel: bool,
        start_preview: Option<PointerMode>,
    ) -> Self {
        let screenshot_mode = screenshot_path.is_some();
        let settings_visible = screenshot_mode || start_with_panel;
        let competing_logi = if screenshot_mode {
            Vec::new()
        } else {
            platform::find_competing_logi_processes()
        };

        if let Some(mode) = start_preview {
            if let Ok(mut st) = app.state.lock() {
                st.preview_until = Some((mode, Instant::now() + Duration::from_secs(4)));
            }
            app.notify_ui();
        }

        Self {
            app,
            active_tab: SettingsTab::Pointer,
            competing_logi,
            last_logi_check: Instant::now(),
            settings_visible,
            last_sent_visible: None,
            quitting: false,
            #[cfg(not(windows))]
            capturer: capture::ScreenCapturer::new(),
            #[cfg(not(windows))]
            magnifier_tex: None,
            #[cfg(not(windows))]
            was_visible: false,
            #[cfg(not(windows))]
            captured_for_press: false,
            #[cfg(not(windows))]
            linux_clock_last_pos: None,
            #[cfg(not(windows))]
            last_config_save: Instant::now(),
            screenshot_path,
            screenshot_requested: false,
            screenshot_saved: false,
            frames_drawn: 0,
        }
    }

    fn is_screenshot_mode(&self) -> bool {
        self.screenshot_path.is_some()
    }

    fn draw_status_dot(ui: &mut egui::Ui, color: egui::Color32) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 14.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.5, color);
    }

    /// Paint a faithful miniature preview of each distinct dot style (Fuzzy / Solid / White Border).
    fn paint_dot_sample(
        painter: &egui::Painter,
        center: egui::Pos2,
        radius: f32,
        rgb: [u8; 3],
        style: DotStyle,
    ) {
        let [cr, cg, cb] = rgb;
        match style {
            DotStyle::SoftLaser => {
                // Pure fuzzy radial fade of the chosen color (NO white center, NO border)
                let steps = 16usize;
                for i in (1..=steps).rev() {
                    let t = i as f32 / steps as f32;
                    let r = radius * (0.18 + t * 1.95);
                    let norm = r / radius;
                    let alpha = ((-norm * norm * 0.72).exp() * 44.0).clamp(2.0, 68.0) as u8;
                    painter.circle_filled(
                        center,
                        r,
                        egui::Color32::from_rgba_unmultiplied(cr, cg, cb, alpha),
                    );
                }
            }
            DotStyle::Solid => {
                // Clean crisp solid circle (NO fuzzy halo, NO white border)
                painter.circle_filled(center, radius, egui::Color32::from_rgb(cr, cg, cb));
            }
            DotStyle::WhiteBorder => {
                // Clean crisp solid circle + crisp white border (NO fuzzy halo)
                painter.circle_filled(center, radius, egui::Color32::from_rgb(cr, cg, cb));
                painter.circle_stroke(
                    center,
                    radius,
                    egui::Stroke::new(2.2_f32, egui::Color32::WHITE),
                );
            }
        }
    }

    fn section_card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
        egui::Frame::none()
            .fill(egui::Color32::from_rgb(38, 41, 49))
            .stroke(egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgb(54, 58, 68),
            ))
            .rounding(8.0)
            .inner_margin(egui::Margin::same(12.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                add_contents(ui);
            });
    }

    fn draw_settings_ui(&mut self, ctx: &egui::Context) {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut hide_clicked = false;
        let mut quit_clicked = false;
        let mut refresh_monitors = false;
        let mut stop_logi_clicked = false;
        let mut trigger_overlay_sync = false;
        let mut resync_clicked = false;

        let app_arc = Arc::clone(&self.app);
        let Ok(mut st) = app_arc.state.lock() else {
            return;
        };

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(26, 28, 34))
                    .inner_margin(egui::Margin::same(0.0)),
            )
            .show(ctx, |ui| {
                // --- Compact Top Header + Status Strip ---
                let (banner_rect, banner_resp) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 40.0),
                    egui::Sense::click_and_drag(),
                );
                #[cfg(not(windows))]
                {
                    if banner_resp.hovered() {
                        ctx.set_cursor_icon(egui::CursorIcon::Grab);
                    }
                    // Start native compositor drag directly on pointer press so Wayland
                    // receives the valid wl_pointer button serial immediately.
                    if banner_resp.hovered() && ui.input(|i| i.pointer.primary_pressed()) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                }
                #[cfg(windows)]
                let _ = banner_resp;
                ui.painter()
                    .rect_filled(banner_rect, 0.0, egui::Color32::from_rgb(209, 238, 0));
                ui.painter().text(
                    banner_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "SPOTLIGHT POINTER",
                    egui::FontId::proportional(15.5),
                    egui::Color32::from_rgb(18, 18, 20),
                );

                // Connection + Quick Mode bar
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(32, 34, 42))
                    .inner_margin(egui::Margin::symmetric(14.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            if let Some(dev) = &st.remote {
                                let dot = if st.remote_held {
                                    egui::Color32::from_rgb(90, 245, 120)
                                } else if dev.diverted_ok {
                                    egui::Color32::from_rgb(185, 232, 40)
                                } else {
                                    egui::Color32::from_rgb(245, 180, 60)
                                };
                                Self::draw_status_dot(ui, dot);
                                let bat = dev
                                    .battery_percent
                                    .map(|p| format!(" · {}%", p))
                                    .unwrap_or_default();
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} ({}{})",
                                        dev.label, dev.transport, bat
                                    ))
                                    .size(12.0)
                                    .strong()
                                    .color(egui::Color32::WHITE),
                                );
                            } else {
                                Self::draw_status_dot(
                                    ui,
                                    egui::Color32::from_rgb(240, 175, 65),
                                );
                                ui.label(
                                    egui::RichText::new("Waiting for Spotlight (press a button)")
                                        .size(12.0)
                                        .color(egui::Color32::from_rgb(205, 210, 220)),
                                );
                            }
                        });
                    });

                // --- Clean 3-Tab Navigation Bar ---
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(22, 24, 30))
                    .inner_margin(egui::Margin::symmetric(14.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            for (tab, label) in [
                                (SettingsTab::Pointer, "  Pointer  "),
                                (SettingsTab::Clock, "  Clock  "),
                                (SettingsTab::Remote, "  Remote  "),
                            ] {
                                if ui.selectable_label(self.active_tab == tab, label).clicked() {
                                    self.active_tab = tab;
                                }
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button("Preview").on_hover_text("Preview active pointer mode for 2 seconds").clicked() {
                                        st.preview_until = Some((
                                            st.config.mode,
                                            Instant::now() + Duration::from_secs(2),
                                        ));
                                        trigger_overlay_sync = true;
                                    }
                                },
                            );
                        });
                    });

                // --- Tab Body ---
                egui::Frame::none()
                    .inner_margin(egui::Margin::same(14.0))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);

                        if !self.competing_logi.is_empty() {
                            egui::Frame::none()
                                .fill(egui::Color32::from_rgb(72, 44, 24))
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    egui::Color32::from_rgb(215, 130, 55),
                                ))
                                .rounding(6.0)
                                .inner_margin(egui::Margin::same(8.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new("Logitech Presentation is running.")
                                                .size(11.5)
                                                .color(egui::Color32::from_rgb(255, 220, 180)),
                                        );
                                        if ui.button("Stop & Re-sync").clicked() {
                                            stop_logi_clicked = true;
                                        }
                                    });
                                });
                        }

                        match self.active_tab {
                            SettingsTab::Pointer => {
                                // Active mode card
                                Self::section_card(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new("Mode")
                                                .strong()
                                                .color(egui::Color32::from_rgb(225, 228, 236)),
                                        );
                                        ui.radio_value(
                                            &mut st.config.mode,
                                            PointerMode::RedDot,
                                            "Laser Pointer",
                                        );
                                        ui.radio_value(
                                            &mut st.config.mode,
                                            PointerMode::Magnifier,
                                            "Magnifier",
                                        );
                                    });
                                    ui.label(
                                        egui::RichText::new(
                                            "Double-press the Spotlight top button to switch modes.",
                                        )
                                        .size(11.0)
                                        .color(egui::Color32::from_rgb(145, 152, 166)),
                                    );
                                });

                                // Laser dot card
                                Self::section_card(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new("LASER POINTER")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(155, 162, 176)),
                                    );
                                    ui.horizontal(|ui| {
                                        for style in [
                                            DotStyle::SoftLaser,
                                            DotStyle::Solid,
                                            DotStyle::WhiteBorder,
                                        ] {
                                            if ui
                                                .radio_value(
                                                    &mut st.config.dot_style,
                                                    style,
                                                    style.label(),
                                                )
                                                .changed()
                                            {
                                                st.config_dirty = true;
                                                trigger_overlay_sync = true;
                                            }
                                        }
                                    });

                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.horizontal(|ui| {
                                                ui.label("Size");
                                                if ui
                                                    .add(
                                                        egui::Slider::new(
                                                            &mut st.config.dot_radius,
                                                            6.0..=48.0,
                                                        )
                                                        .suffix(" px")
                                                        .fixed_decimals(0),
                                                    )
                                                    .changed()
                                                {
                                                    st.config_dirty = true;
                                                    trigger_overlay_sync = true;
                                                }
                                            });
                                            ui.horizontal(|ui| {
                                                ui.label("Color");
                                                if ui
                                                    .color_edit_button_srgb(&mut st.config.dot_color)
                                                    .changed()
                                                {
                                                    st.config_dirty = true;
                                                    trigger_overlay_sync = true;
                                                }
                                                let presets: &[(&str, [u8; 3])] = &[
                                                    ("Red", [245, 24, 24]),
                                                    ("Green", [40, 225, 95]),
                                                    ("Amber", [255, 195, 20]),
                                                    ("Cyan", [35, 205, 245]),
                                                ];
                                                for &(name, rgb) in presets {
                                                    if ui
                                                        .selectable_label(
                                                            st.config.dot_color == rgb,
                                                            name,
                                                        )
                                                        .clicked()
                                                    {
                                                        st.config.dot_color = rgb;
                                                        st.config_dirty = true;
                                                        trigger_overlay_sync = true;
                                                    }
                                                }
                                            });
                                        });

                                        let (swatch_rect, _) = ui.allocate_exact_size(
                                            egui::vec2(52.0, 52.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(
                                            swatch_rect,
                                            6.0,
                                            egui::Color32::from_rgb(20, 22, 28),
                                        );
                                        ui.painter().rect_stroke(
                                            swatch_rect,
                                            6.0,
                                            egui::Stroke::new(
                                                1.0_f32,
                                                egui::Color32::from_rgb(60, 64, 74),
                                            ),
                                        );
                                        let sample_r =
                                            (st.config.dot_radius * 0.44).clamp(4.0, 14.0);
                                        Self::paint_dot_sample(
                                            ui.painter(),
                                            swatch_rect.center(),
                                            sample_r,
                                            st.config.dot_color,
                                            st.config.dot_style,
                                        );
                                    });
                                });

                                // Magnifier card
                                Self::section_card(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new("MAGNIFIER")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(155, 162, 176)),
                                    );
                                    ui.horizontal(|ui| {
                                        ui.label("Size");
                                        if ui
                                            .add(
                                                egui::Slider::new(
                                                    &mut st.config.magnifier_radius,
                                                    60.0..=260.0,
                                                )
                                                .suffix(" px")
                                                .fixed_decimals(0),
                                            )
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                            trigger_overlay_sync = true;
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label("Zoom");
                                        if ui
                                            .add(
                                                egui::Slider::new(
                                                    &mut st.config.magnifier_zoom,
                                                    1.5..=4.0,
                                                )
                                                .suffix("x")
                                                .fixed_decimals(1),
                                            )
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                            trigger_overlay_sync = true;
                                        }
                                    });
                                    #[cfg(target_os = "linux")]
                                    if platform::is_wayland() {
                                        ui.horizontal(|ui| {
                                            match capture::wayland_capture_status() {
                                                capture::WaylandCaptureStatus::Active => {
                                                    ui.label(
                                                        egui::RichText::new("Live capture ready")
                                                            .size(11.0)
                                                            .color(egui::Color32::from_rgb(130, 225, 145)),
                                                    );
                                                    if ui
                                                        .small_button("Switch Screen")
                                                        .on_hover_text(
                                                            "Pick a different display (e.g. external projector) for live Magnifier",
                                                        )
                                                        .clicked()
                                                    {
                                                        st.config.wayland_screencast_token = None;
                                                        st.config_dirty = true;
                                                        capture::restart_wayland_portal_capture();
                                                    }
                                                }
                                                capture::WaylandCaptureStatus::PendingApproval => {
                                                    ui.label(
                                                        egui::RichText::new("Approve Ubuntu screen share dialog…")
                                                            .size(11.0)
                                                            .color(egui::Color32::from_rgb(245, 200, 95)),
                                                    );
                                                }
                                                capture::WaylandCaptureStatus::Idle => {
                                                    if ui.button("Enable Live Magnifier").clicked() {
                                                        capture::start_wayland_portal_capture(
                                                            st.config.wayland_screencast_token.clone(),
                                                            true,
                                                        );
                                                    }
                                                }
                                                capture::WaylandCaptureStatus::DeniedOrUnavailable => {
                                                    if ui.button("Retry Live Magnifier").clicked() {
                                                        capture::start_wayland_portal_capture(None, true);
                                                    }
                                                }
                                            }
                                        });
                                    }
                                });
                            }

                            SettingsTab::Clock => {
                                Self::section_card(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .checkbox(
                                                &mut st.config.clock_enabled,
                                                "Show always-on-top clock",
                                            )
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                            trigger_overlay_sync = true;
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        if ui
                                            .checkbox(
                                                &mut st.config.clock_transparent_bg,
                                                "Transparent background",
                                            )
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                            trigger_overlay_sync = true;
                                        }
                                        if ui.checkbox(&mut st.config.clock_24h, "24h").changed() {
                                            st.config_dirty = true;
                                            trigger_overlay_sync = true;
                                        }
                                        if ui
                                            .checkbox(&mut st.config.clock_show_seconds, "Seconds")
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                            trigger_overlay_sync = true;
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label("Size");
                                        if ui
                                            .add(
                                                egui::Slider::new(
                                                    &mut st.config.clock_size,
                                                    18.0..=240.0,
                                                )
                                                .suffix(" px")
                                                .fixed_decimals(0),
                                            )
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                            trigger_overlay_sync = true;
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label("Color");
                                        if ui
                                            .color_edit_button_srgb(&mut st.config.clock_color)
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                            trigger_overlay_sync = true;
                                        }
                                        let presets: &[(&str, [u8; 3])] = &[
                                            ("White", [248, 250, 255]),
                                            ("Yellow", [255, 225, 60]),
                                            ("Red", [255, 65, 65]),
                                            ("Cyan", [65, 225, 255]),
                                        ];
                                        for &(name, rgb) in presets {
                                            if ui
                                                .selectable_label(st.config.clock_color == rgb, name)
                                                .clicked()
                                            {
                                                st.config.clock_color = rgb;
                                                st.config_dirty = true;
                                                trigger_overlay_sync = true;
                                            }
                                        }
                                    });
                                });

                                Self::section_card(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new("PLACEMENT")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(155, 162, 176)),
                                    );
                                    ui.horizontal(|ui| {
                                        for pos in [
                                            ClockPosition::TopLeft,
                                            ClockPosition::TopRight,
                                            ClockPosition::BottomLeft,
                                            ClockPosition::BottomRight,
                                        ] {
                                            let is_active = st.config.clock_custom_pos.is_none()
                                                && st.config.clock_position == pos;
                                            if ui
                                                .selectable_label(is_active, pos.label())
                                                .clicked()
                                            {
                                                st.config.clock_position = pos;
                                                st.config.clock_custom_pos = None;
                                                st.config_dirty = true;
                                                trigger_overlay_sync = true;
                                            }
                                        }
                                    });

                                    let monitors_clone = st.monitors.clone();
                                    ui.horizontal(|ui| {
                                        ui.label("Display");
                                        let cur_label = match st.config.clock_monitor_name.as_deref()
                                        {
                                            None => "Primary Display".to_string(),
                                            Some(CLOCK_MONITOR_SAME_AS_POINTER) => {
                                                "Same as Pointer".to_string()
                                            }
                                            Some(other) => other.to_string(),
                                        };
                                        egui::ComboBox::from_id_salt("clock_monitor_combo")
                                            .selected_text(cur_label)
                                            .width(215.0)
                                            .show_ui(ui, |ui| {
                                                if ui
                                                    .selectable_label(
                                                        st.config.clock_monitor_name.is_none(),
                                                        "Primary Display",
                                                    )
                                                    .clicked()
                                                {
                                                    st.config.clock_monitor_name = None;
                                                    st.config.clock_custom_pos = None;
                                                    st.config_dirty = true;
                                                    refresh_monitors = true;
                                                }
                                                if ui
                                                    .selectable_label(
                                                        st.config.clock_monitor_name.as_deref()
                                                            == Some(CLOCK_MONITOR_SAME_AS_POINTER),
                                                        "Same as Pointer",
                                                    )
                                                    .clicked()
                                                {
                                                    st.config.clock_monitor_name = Some(
                                                        CLOCK_MONITOR_SAME_AS_POINTER.to_string(),
                                                    );
                                                    st.config.clock_custom_pos = None;
                                                    st.config_dirty = true;
                                                    refresh_monitors = true;
                                                }
                                                for mon in &monitors_clone {
                                                    let sel =
                                                        st.config.clock_monitor_name.as_deref()
                                                            == Some(mon.name.as_str());
                                                    if ui.selectable_label(sel, &mon.name).clicked()
                                                    {
                                                        st.config.clock_monitor_name =
                                                            Some(mon.name.clone());
                                                        st.config.clock_custom_pos = None;
                                                        st.config_dirty = true;
                                                        refresh_monitors = true;
                                                    }
                                                }
                                            });
                                        if ui.button("↻").on_hover_text("Refresh displays").clicked()
                                        {
                                            refresh_monitors = true;
                                        }
                                    });
                                    let placement_hint = match st.config.clock_custom_pos {
                                        Some((cx, cy)) => format!(
                                            "Saved position ({}, {}) — drag to move, double-click clock to open Settings, or pick a corner to snap.",
                                            cx, cy
                                        ),
                                        None => "Tip: Drag the clock to move it (saved). Double-click the clock anytime to open Settings.".to_string(),
                                    };
                                    ui.label(
                                        egui::RichText::new(placement_hint)
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(145, 152, 166)),
                                    );
                                });
                            }

                            SettingsTab::Remote => {
                                Self::section_card(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new("PRESENTATION DISPLAY & MOTION")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(155, 162, 176)),
                                    );
                                    let monitors_clone = st.monitors.clone();
                                    let active_mon_label = st.active_monitor.name.clone();
                                    let is_auto = st.config.target_monitor_name.is_none();
                                    let is_all = st.config.target_monitor_name.as_deref()
                                        == Some(POINTER_TARGET_ALL_DISPLAYS);
                                    ui.horizontal(|ui| {
                                        ui.label("Pointer Display");
                                        let cur_label = match st.config.target_monitor_name.as_deref()
                                        {
                                            None => "Auto (Projector)".to_string(),
                                            Some(POINTER_TARGET_ALL_DISPLAYS) => {
                                                "All Displays".to_string()
                                            }
                                            Some(other) => other.to_string(),
                                        };
                                        egui::ComboBox::from_id_salt("target_monitor_combo")
                                            .selected_text(cur_label)
                                            .width(175.0)
                                            .show_ui(ui, |ui| {
                                                if ui
                                                    .selectable_label(is_auto, "Auto (Projector)")
                                                    .clicked()
                                                {
                                                    st.config.target_monitor_name = None;
                                                    st.config_dirty = true;
                                                    refresh_monitors = true;
                                                }
                                                if ui
                                                    .selectable_label(is_all, "All Displays")
                                                    .clicked()
                                                {
                                                    st.config.target_monitor_name = Some(
                                                        POINTER_TARGET_ALL_DISPLAYS.to_string(),
                                                    );
                                                    st.config_dirty = true;
                                                    refresh_monitors = true;
                                                }
                                                for mon in &monitors_clone {
                                                    let sel =
                                                        st.config.target_monitor_name.as_deref()
                                                            == Some(mon.name.as_str());
                                                    if ui.selectable_label(sel, &mon.name).clicked()
                                                    {
                                                        st.config.target_monitor_name =
                                                            Some(mon.name.clone());
                                                        st.config_dirty = true;
                                                        refresh_monitors = true;
                                                    }
                                                }
                                            });
                                        if ui.button("↻").on_hover_text("Refresh displays").clicked()
                                        {
                                            refresh_monitors = true;
                                        }
                                    });
                                    if is_auto {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "Active: {}",
                                                active_mon_label
                                            ))
                                            .size(10.5)
                                            .color(egui::Color32::from_rgb(145, 165, 182)),
                                        );
                                    }
                                    ui.horizontal(|ui| {
                                        ui.label("Gyro Sensitivity");
                                        if ui
                                            .add(
                                                egui::Slider::new(
                                                    &mut st.config.gyro_sensitivity,
                                                    0.2..=3.0,
                                                )
                                                .suffix("x")
                                                .fixed_decimals(2),
                                            )
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                        }
                                    });
                                    ui.horizontal(|ui| {
                                        if ui.button("Re-center").clicked() {
                                            st.recenter_pointer();
                                            trigger_overlay_sync = true;
                                        }
                                        if ui.button("Re-sync Remote").clicked() {
                                            resync_clicked = true;
                                        }
                                        if ui
                                            .button("Open Log")
                                            .on_hover_text(format!(
                                                "Open diagnostic log ({})",
                                                diag::log_path().display()
                                            ))
                                            .clicked()
                                        {
                                            diag::open_log_file();
                                        }
                                    });
                                });

                                Self::section_card(ui, |ui| {
                                    ui.label(
                                        egui::RichText::new("BEHAVIOR & TEST FALLBACKS")
                                            .size(11.0)
                                            .color(egui::Color32::from_rgb(155, 162, 176)),
                                    );
                                    let mut keep_visible = !st.config.clear_on_release;
                                    if ui
                                        .checkbox(
                                            &mut keep_visible,
                                            "Keep visible after releasing button",
                                        )
                                        .changed()
                                    {
                                        st.config.clear_on_release = !keep_visible;
                                        st.config_dirty = true;
                                        trigger_overlay_sync = true;
                                    }
                                    ui.horizontal(|ui| {
                                        if ui
                                            .checkbox(
                                                &mut st.config.allow_middle_mouse_fallback,
                                                "Middle-Mouse test",
                                            )
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                        }
                                        if ui
                                            .checkbox(&mut st.config.allow_f9_fallback, "F9 test")
                                            .changed()
                                        {
                                            st.config_dirty = true;
                                        }
                                    });
                                    if let Some(note) = &st.status_note {
                                        ui.label(
                                            egui::RichText::new(note)
                                                .size(11.0)
                                                .color(egui::Color32::from_rgb(155, 175, 165)),
                                        );
                                    }
                                    if let Some(ev) = &st.last_raw_event {
                                        ui.label(
                                            egui::RichText::new(format!("Last event: {}", ev))
                                                .size(11.0)
                                                .color(egui::Color32::from_rgb(145, 160, 178)),
                                        );
                                    }
                                });
                            }
                        }
                    });

                // --- Clean Footer ---
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgb(22, 24, 30))
                        .inner_margin(egui::Margin::symmetric(14.0, 9.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                #[cfg(windows)]
                                ui.label(
                                    egui::RichText::new("Click tray icon anytime to reopen")
                                        .size(11.0)
                                        .color(egui::Color32::from_rgb(130, 136, 150)),
                                );
                                #[cfg(not(windows))]
                                {
                                    #[cfg(target_os = "linux")]
                                    let hint = if self.app.has_native_linux_clock() {
                                        "Double-click clock anytime to reopen"
                                    } else if platform::is_wayland() {
                                        "Wayland: keep window open behind slides"
                                    } else {
                                        ""
                                    };
                                    #[cfg(not(target_os = "linux"))]
                                    let hint = "";
                                    if !hint.is_empty() {
                                        ui.label(
                                            egui::RichText::new(hint)
                                                .size(10.5)
                                                .color(egui::Color32::from_rgb(130, 136, 150)),
                                        );
                                    }
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if !self.is_screenshot_mode() && ui.button("Quit").clicked()
                                        {
                                            quit_clicked = true;
                                        }
                                        #[cfg(windows)]
                                        if !self.is_screenshot_mode()
                                            && ui.button("Hide to Tray").clicked()
                                        {
                                            hide_clicked = true;
                                        }
                                        #[cfg(not(windows))]
                                        if !self.is_screenshot_mode()
                                            && ui.button("Minimize").clicked()
                                        {
                                            ctx.send_viewport_cmd(
                                                egui::ViewportCommand::Minimized(true),
                                            );
                                        }
                                    },
                                );
                            });
                        });
                });
            });

        drop(st);

        if resync_clicked {
            diag::log("Settings UI: user clicked Re-sync Remote");
            self.app.request_force_reconnect();
        }

        if stop_logi_clicked {
            let n = platform::stop_competing_logi_processes();
            self.competing_logi = platform::find_competing_logi_processes();
            if let Ok(mut st) = self.app.state.lock() {
                st.status_note = Some(format!("Stopped {} Logitech process(es) — re-syncing", n));
            }
            self.app.request_force_reconnect();
        }
        if refresh_monitors {
            if let Ok(mut st) = self.app.state.lock() {
                st.refresh_monitors();
            }
            trigger_overlay_sync = true;
        }
        if trigger_overlay_sync {
            self.app.notify_ui();
        }
        if hide_clicked {
            #[cfg(windows)]
            {
                // Close the Settings viewport completely (run_and_return) so the GPU/winit loop
                // shuts down cleanly and consumes 0% CPU while minimized to the system tray!
                if let Ok(st) = self.app.state.lock() {
                    st.config.save();
                }
                self.settings_visible = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx.request_repaint();
            }
            #[cfg(not(windows))]
            {
                self.settings_visible = false;
            }
        }
        if quit_clicked {
            self.quitting = true;
            if let Ok(st) = self.app.state.lock() {
                st.config.save();
            }
            self.app.stop_requested.store(true, Ordering::Release);
            self.app.wake_hid_worker();
            self.app.wake_main_ui();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            ctx.request_repaint();
        }
    }

    #[cfg(not(windows))]
    fn render_linux_overlay(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "linux")]
        if self.app.has_native_linux_overlay() {
            // Native 32-bit ARGB X11/XWayland overlay thread owns pointer/magnifier rendering.
            return;
        }
        let is_wayland = platform::is_wayland();
        let job = {
            if let Ok(mut st) = self.app.state.lock() {
                st.active_overlay_mode().map(|mode| {
                    let (cx, cy, mon, all_displays) = st.resolve_overlay_screen_pos();
                    let span = if all_displays && !is_wayland {
                        let left = st.monitors.iter().map(|m| m.left).min().unwrap_or(0);
                        let top = st.monitors.iter().map(|m| m.top).min().unwrap_or(0);
                        let right = st.monitors.iter().map(|m| m.right()).max().unwrap_or(1920);
                        let bottom = st.monitors.iter().map(|m| m.bottom()).max().unwrap_or(1080);
                        platform::MonitorRect {
                            name: "All Displays".to_string(),
                            friendly_name: String::new(),
                            left,
                            top,
                            width: (right - left).max(320),
                            height: (bottom - top).max(240),
                            is_primary: false,
                            is_internal: false,
                            dpi_scale: mon.dpi_scale,
                        }
                    } else {
                        mon
                    };
                    (mode, span, cx, cy, st.pointer_pos, st.config.clone())
                })
            } else {
                None
            }
        };

        let Some((mode, mon, cx, cy, norm_pos, cfg)) = job else {
            if self.was_visible {
                self.capturer.on_release();
                self.magnifier_tex = None;
                self.was_visible = false;
                self.captured_for_press = false;
            }
            return;
        };

        self.was_visible = true;
        // Lazily capture screen snapshot ONLY when actually in Magnifier mode so
        // RedDot laser pointer presses have zero capture latency or subprocess overhead.
        if mode == PointerMode::Magnifier && !self.captured_for_press {
            self.capturer.on_press(mon.clone());
            self.captured_for_press = true;
        }

        let vp_id = egui::ViewportId::from_hash_of("spotlight_linux_overlay");
        let mut builder = egui::ViewportBuilder::default()
            .with_title("Spotlight Overlay")
            .with_transparent(true)
            .with_decorations(false)
            .with_taskbar(false)
            .with_mouse_passthrough(true)
            .with_active(false)
            .with_window_level(egui::WindowLevel::AlwaysOnTop);
        if is_wayland {
            // Wayland forbids client-side window positioning; fullscreen transparent
            // click-through spans the entire display cleanly.
            builder = builder.with_fullscreen(true);
        } else {
            builder = builder
                .with_position(egui::pos2(mon.left as f32, mon.top as f32))
                .with_inner_size(egui::vec2(
                    mon.width.max(320) as f32,
                    mon.height.max(240) as f32,
                ));
        }

        ctx.show_viewport_immediate(vp_id, builder, |ctx, _class| {
            let screen = ctx.screen_rect();
            let center = if is_wayland {
                egui::pos2(
                    screen.left() + norm_pos.0 * screen.width(),
                    screen.top() + norm_pos.1 * screen.height(),
                )
            } else {
                egui::pos2(
                    screen.left() + (cx - mon.left) as f32,
                    screen.top() + (cy - mon.top) as f32,
                )
            };
            egui::CentralPanel::default()
                .frame(egui::Frame::none())
                .show(ctx, |ui| {
                    let painter = ui.painter();
                    match mode {
                        PointerMode::RedDot => {
                            Self::paint_dot_sample(
                                painter,
                                center,
                                cfg.dot_radius,
                                cfg.dot_color,
                                cfg.dot_style,
                            );
                        }
                        PointerMode::Magnifier => {
                            let mag_r = cfg.magnifier_radius;
                            let mag_zoom = cfg.magnifier_zoom;
                            let src_half = (mag_r / mag_zoom).ceil().max(16.0) as i32;
                            if let Some(img) = self.capturer.capture_region(
                                cx - src_half,
                                cy - src_half,
                                (src_half * 2) as u32,
                                (src_half * 2) as u32,
                            ) {
                                if let Some(tex) = self.magnifier_tex.as_mut() {
                                    tex.set(img, egui::TextureOptions::LINEAR);
                                } else {
                                    self.magnifier_tex = Some(ctx.load_texture(
                                        "linux_mag",
                                        img,
                                        egui::TextureOptions::LINEAR,
                                    ));
                                }
                            }
                            if let Some(tex) = &self.magnifier_tex {
                                let mut mesh = egui::Mesh::with_texture(tex.id());
                                let segs = 72usize;
                                mesh.vertices.push(egui::epaint::Vertex {
                                    pos: center,
                                    uv: egui::pos2(0.5, 0.5),
                                    color: egui::Color32::WHITE,
                                });
                                for i in 0..=segs {
                                    let a = (i as f32 / segs as f32) * std::f32::consts::TAU;
                                    let (sa, ca) = a.sin_cos();
                                    mesh.vertices.push(egui::epaint::Vertex {
                                        pos: egui::pos2(
                                            center.x + mag_r * ca,
                                            center.y + mag_r * sa,
                                        ),
                                        uv: egui::pos2(0.5 + 0.5 * ca, 0.5 + 0.5 * sa),
                                        color: egui::Color32::WHITE,
                                    });
                                }
                                for i in 1..=segs {
                                    mesh.indices.push(0);
                                    mesh.indices.push(i as u32);
                                    mesh.indices.push((i + 1) as u32);
                                }
                                painter.add(egui::Shape::mesh(mesh));
                            } else {
                                // Graceful Wayland fallback when silent screen capture isn't available:
                                // render a crisp spotlight highlight lens instead of an empty black disk.
                                painter.circle_filled(
                                    center,
                                    mag_r,
                                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                                );
                            }
                            painter.circle_stroke(
                                center,
                                mag_r,
                                egui::Stroke::new(3.0_f32, egui::Color32::from_rgb(245, 248, 255)),
                            );
                        }
                    }
                });
        });
        ctx.request_repaint_after(Duration::from_millis(16));
    }

    #[cfg(not(windows))]
    fn render_linux_clock_overlay(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "linux")]
        if self.app.has_native_linux_clock() {
            // Native 32-bit ARGB X11/XWayland clock overlay thread owns clock rendering & drag.
            return;
        }
        let job = {
            if let Ok(st) = self.app.state.lock() {
                if st.config.clock_enabled {
                    Some((
                        st.clock_monitor.clone(),
                        st.monitors.clone(),
                        st.config.clone(),
                    ))
                } else {
                    None
                }
            } else {
                None
            }
        };

        let Some((mon, all_mons, cfg)) = job else {
            self.linux_clock_last_pos = None;
            return;
        };

        let text = config::format_local_time(cfg.clock_24h, cfg.clock_show_seconds);
        let font_sz = cfg.clock_size.clamp(18.0, 240.0);
        let max_w = (mon.width as f32 - 32.0).max(160.0);
        let max_h = (mon.height as f32 - 32.0).max(64.0);
        let est_w = (text.len() as f32 * font_sz * 0.62 + font_sz * 0.9).clamp(96.0, max_w);
        let est_h = (font_sz * 1.48).clamp(32.0, max_h);
        let margin = 20.0_f32;
        let (x, y) = if let Some((cx, cy)) = cfg.clock_custom_pos {
            let dl = all_mons.iter().map(|m| m.left).min().unwrap_or(mon.left) as f32;
            let dt = all_mons.iter().map(|m| m.top).min().unwrap_or(mon.top) as f32;
            let dr = all_mons
                .iter()
                .map(|m| m.right())
                .max()
                .unwrap_or(mon.right()) as f32;
            let db = all_mons
                .iter()
                .map(|m| m.bottom())
                .max()
                .unwrap_or(mon.bottom()) as f32;
            (
                (cx as f32).clamp(dl, (dr - est_w).max(dl)),
                (cy as f32).clamp(dt, (db - est_h).max(dt)),
            )
        } else {
            match cfg.clock_position {
                ClockPosition::TopRight => (
                    mon.left as f32 + mon.width as f32 - est_w - margin,
                    mon.top as f32 + margin,
                ),
                ClockPosition::TopLeft => (mon.left as f32 + margin, mon.top as f32 + margin),
                ClockPosition::BottomRight => (
                    mon.left as f32 + mon.width as f32 - est_w - margin,
                    mon.top as f32 + mon.height as f32 - est_h - margin,
                ),
                ClockPosition::BottomLeft => (
                    mon.left as f32 + margin,
                    mon.top as f32 + mon.height as f32 - est_h - margin,
                ),
            }
        };

        let desired_pos = (x.round() as i32, y.round() as i32);
        let is_wayland = platform::is_wayland();
        let needs_reposition = !is_wayland && self.linux_clock_last_pos != Some(desired_pos);

        let vp_id = egui::ViewportId::from_hash_of("spotlight_linux_clock");
        let mut builder = egui::ViewportBuilder::default()
            .with_title("Spotlight Pointer Clock")
            .with_transparent(true)
            .with_decorations(false)
            .with_taskbar(false)
            .with_active(false)
            .with_window_level(egui::WindowLevel::AlwaysOnTop)
            .with_inner_size(egui::vec2(est_w, est_h));
        if needs_reposition {
            builder = builder.with_position(egui::pos2(x, y));
            self.linux_clock_last_pos = Some(desired_pos);
        }

        let mut moved_to: Option<(i32, i32)> = None;
        let mut double_clicked = false;
        ctx.show_viewport_immediate(vp_id, builder, |ctx, _class| {
            let rect = ctx.screen_rect();
            egui::CentralPanel::default()
                .frame(egui::Frame::none())
                .show(ctx, |ui| {
                    let resp = ui.interact(
                        rect,
                        egui::Id::new("linux_clock_drag_area"),
                        egui::Sense::click_and_drag(),
                    );
                    if resp.hovered() || resp.dragged() {
                        ctx.set_cursor_icon(egui::CursorIcon::Grab);
                    }
                    if resp.double_clicked() {
                        double_clicked = true;
                    } else if resp.drag_started() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }

                    let painter = ui.painter();
                    if !cfg.clock_transparent_bg {
                        painter.rect_filled(
                            rect,
                            (est_h * 0.24).clamp(6.0, 20.0),
                            egui::Color32::from_rgba_unmultiplied(18, 20, 26, 200),
                        );
                        painter.rect_stroke(
                            rect,
                            (est_h * 0.24).clamp(6.0, 20.0),
                            egui::Stroke::new(
                                1.5_f32,
                                egui::Color32::from_rgba_unmultiplied(240, 244, 250, 55),
                            ),
                        );
                    }
                    let [cr, cg, cb] = cfg.clock_color;
                    let shadow_off = (font_sz * 0.05).clamp(1.0, 3.0);
                    painter.text(
                        rect.center() + egui::vec2(shadow_off, shadow_off),
                        egui::Align2::CENTER_CENTER,
                        &text,
                        egui::FontId::proportional(font_sz),
                        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 175),
                    );
                    painter.text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        &text,
                        egui::FontId::proportional(font_sz),
                        egui::Color32::from_rgb(cr, cg, cb),
                    );
                });

            if !needs_reposition {
                if let Some(outer) = ctx.input(|i| i.viewport().outer_rect) {
                    let cur = (outer.min.x.round() as i32, outer.min.y.round() as i32);
                    if (cur.0 - desired_pos.0).abs() > 2 || (cur.1 - desired_pos.1).abs() > 2 {
                        moved_to = Some(cur);
                    }
                }
            }
        });

        if double_clicked {
            diag::log("Clock overlay double-clicked -> opening Settings");
            self.settings_visible = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if let Some(pos) = moved_to {
            self.linux_clock_last_pos = Some(pos);
            if let Ok(mut st) = self.app.state.lock() {
                st.config.clock_custom_pos = Some(pos);
                st.config.save();
                st.config_dirty = false;
            }
        }
        // Sleep until the next visible clock tick instead of repainting 4x/sec while idle.
        // Pointer/drag/click input events still wake egui immediately.
        let repaint_delay = if cfg.clock_show_seconds {
            Duration::from_millis(500)
        } else {
            let secs_into_min = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() % 60)
                .unwrap_or(0);
            let secs_left = (60 - secs_into_min).clamp(1, 15);
            Duration::from_secs(secs_left)
        };
        ctx.request_repaint_after(repaint_delay);
    }

    fn save_color_image_png(path: &str, image: &egui::ColorImage) -> Result<(), String> {
        let [w, h] = image.size;
        let file = std::path::Path::new(path);
        if let Some(parent) = file.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create directory {:?}: {}", parent, e))?;
            }
        }
        image::save_buffer_with_format(
            file,
            image.as_raw(),
            w as u32,
            h as u32,
            image::ColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .map_err(|e| format!("failed to save PNG {:?}: {}", file, e))
    }
}

impl eframe::App for SpotlightSettingsApp {
    #[cfg(not(windows))]
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Ensure transparent Linux viewports (clock transparent bg & fallback overlay)
        // clear to alpha=0 instead of opaque dark gray/black.
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.is_screenshot_mode() {
            let mut should_quit = false;
            let mut should_close_only = false;
            let mut bring_to_front = false;
            if let Ok(mut st) = self.app.state.lock() {
                if st.toggle_settings_requested {
                    #[cfg(windows)]
                    {
                        should_close_only = true;
                    }
                    #[cfg(not(windows))]
                    {
                        self.settings_visible = !self.settings_visible;
                    }
                    st.toggle_settings_requested = false;
                }
                if st.close_settings_requested {
                    should_close_only = true;
                    st.close_settings_requested = false;
                }
                if st.show_settings_requested {
                    self.settings_visible = true;
                    bring_to_front = true;
                    st.show_settings_requested = false;
                }
                if st.quit_requested || self.app.stop_requested.load(Ordering::Acquire) {
                    should_quit = true;
                    st.quit_requested = false;
                }
            }
            if should_quit {
                self.quitting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx.request_repaint();
                return;
            }
            #[cfg(windows)]
            if should_close_only {
                if let Ok(st) = self.app.state.lock() {
                    st.config.save();
                }
                self.settings_visible = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx.request_repaint();
                return;
            }

            #[cfg(windows)]
            if bring_to_front {
                let _ = self.last_sent_visible;
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            #[cfg(not(windows))]
            if bring_to_front {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }

            if self.settings_visible && self.last_logi_check.elapsed() >= Duration::from_secs(3) {
                self.competing_logi = platform::find_competing_logi_processes();
                self.last_logi_check = Instant::now();
            }

            #[cfg(not(windows))]
            {
                let _ = (self.last_sent_visible, should_close_only);
                #[cfg(target_os = "linux")]
                if let Some(tok) = capture::take_new_wayland_restore_token() {
                    if let Ok(mut st) = self.app.state.lock() {
                        st.config.wayland_screencast_token = Some(tok);
                        st.config.save();
                        st.config_dirty = false;
                    }
                }
                if self.last_config_save.elapsed() >= Duration::from_secs(2) {
                    if let Ok(mut st) = self.app.state.lock() {
                        if st.config_dirty {
                            st.config.save();
                            st.config_dirty = false;
                        }
                    }
                    self.last_config_save = Instant::now();
                }
                self.render_linux_overlay(ctx);
                self.render_linux_clock_overlay(ctx);
            }
        }

        if self.settings_visible || self.is_screenshot_mode() {
            self.draw_settings_ui(ctx);
        }

        if let Some(path) = self.screenshot_path.clone() {
            let captured = ctx.input(|i| {
                i.raw.events.iter().find_map(|ev| {
                    if let egui::Event::Screenshot { image, .. } = ev {
                        Some(Arc::clone(image))
                    } else {
                        None
                    }
                })
            });
            if let Some(img) = captured {
                if let Err(err) = Self::save_color_image_png(&path, &img) {
                    eprintln!("spotlight-pointer: {}", err);
                }
                self.screenshot_saved = true;
                self.screenshot_path = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            self.frames_drawn += 1;
            if self.frames_drawn >= 10 && !self.screenshot_requested {
                self.screenshot_requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot);
            }
            if self.frames_drawn >= 180 && !self.screenshot_saved {
                self.screenshot_path = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            ctx.request_repaint();
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.app.settings_open.store(false, Ordering::Release);
        self.app.clear_egui_ctx();
        if !self.is_screenshot_mode() {
            if let Ok(st) = self.app.state.lock() {
                st.config.save();
            }
        }
        #[cfg(not(windows))]
        {
            if !self.is_screenshot_mode() {
                diag::log("Clean shutdown");
            }
            self.app.stop_requested.store(true, Ordering::Release);
            self.app.wake_hid_worker();
            #[cfg(target_os = "linux")]
            self.app.wake_linux_overlay();
        }
        #[cfg(windows)]
        if self.quitting {
            self.app.stop_requested.store(true, Ordering::Release);
            self.app.wake_hid_worker();
            self.app.wake_main_ui();
        }
    }
}

struct CliArgs {
    screenshot_path: Option<String>,
    start_with_panel: bool,
    start_preview: Option<PointerMode>,
    preview_clock: bool,
    preview_clock_transparent: bool,
    list_devices: bool,
    test_remote: bool,
    test_seconds: Option<u64>,
    show_help: bool,
}

fn parse_args_from<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut screenshot_path = None;
    let mut start_with_panel = false;
    let mut start_preview = None;
    let mut preview_clock = false;
    let mut preview_clock_transparent = false;
    let mut list_devices = false;
    let mut test_remote = false;
    let mut test_seconds = None;
    let mut show_help = false;
    let mut it = args.into_iter();

    while let Some(arg) = it.next() {
        let arg = arg.as_ref();
        if arg == "--screenshot" {
            let path = it
                .next()
                .ok_or_else(|| "missing file path after --screenshot".to_string())?;
            screenshot_path = Some(path.as_ref().to_string());
        } else if let Some(rest) = arg.strip_prefix("--screenshot=") {
            if rest.is_empty() {
                return Err("missing file path in --screenshot=<path>".to_string());
            }
            screenshot_path = Some(rest.to_string());
        } else if arg == "--panel" {
            start_with_panel = true;
        } else if arg == "--preview-dot" {
            start_preview = Some(PointerMode::RedDot);
        } else if arg == "--preview-magnifier" {
            start_preview = Some(PointerMode::Magnifier);
        } else if arg == "--preview-clock" {
            preview_clock = true;
        } else if arg == "--preview-clock-transparent" {
            preview_clock = true;
            preview_clock_transparent = true;
        } else if arg == "--list-devices" {
            list_devices = true;
        } else if arg == "--test-remote" {
            test_remote = true;
        } else if let Some(rest) = arg.strip_prefix("--test-seconds=") {
            test_seconds = Some(
                rest.parse::<u64>()
                    .map_err(|_| format!("invalid seconds: {}", rest))?,
            );
        } else if arg == "--help" || arg == "-h" {
            show_help = true;
        } else {
            return Err(format!("unknown argument: {}", arg));
        }
    }

    Ok(CliArgs {
        screenshot_path,
        start_with_panel,
        start_preview,
        preview_clock,
        preview_clock_transparent,
        list_devices,
        test_remote,
        test_seconds,
        show_help,
    })
}

fn load_app_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/icon.png");
    let img = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn main() {
    platform::init_dpi_awareness();

    let cli = match parse_args_from(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            platform::attach_parent_console_if_needed();
            eprintln!("spotlight-pointer: {}", err);
            std::process::exit(2);
        }
    };

    if cli.show_help || cli.list_devices || cli.test_remote {
        platform::attach_parent_console_if_needed();
    }

    if cli.show_help {
        println!(
            "Spotlight Pointer — Laser Dot, Magnifier & Clock for Logitech Spotlight (Windows & Ubuntu)\n\
             Usage: spotlight-pointer [--panel] [--list-devices] [--test-remote [--test-seconds=N]]\n\
             Controls:\n\
             - Hold Spotlight top button: show & move Laser Dot or Magnifier (OS mouse stays untouched)\n\
             - Release top button: hide overlay (last position is remembered for next press)\n\
             - Double-press top button: switch between Laser Dot and Magnifier\n\
             - Next / Back buttons: native slide control\n\
             - System Tray icon click / right-click: open Settings, toggle Clock, or quit"
        );
        return;
    }

    if cli.list_devices {
        println!("Logitech HID devices:");
        hidpp::print_hid_devices();
        println!("\nDisplays:");
        let mons = platform::enumerate_monitors();
        let auto_proj = state::choose_auto_projector(&mons);
        for m in &mons {
            let tag = if m.name == auto_proj.name {
                " [Auto Projector]"
            } else {
                ""
            };
            println!(
                "  {} @ ({}, {}) {}x{} ({}% DPI, internal={}){}",
                m.name, m.left, m.top, m.width, m.height, m.dpi_scale, m.is_internal, tag
            );
        }
        let logi = platform::find_competing_logi_processes();
        if !logi.is_empty() {
            println!("\nCompeting Logitech processes running:");
            for (pid, name) in logi {
                println!("  PID {} — {}", pid, name);
            }
        }
        return;
    }

    if cli.test_remote {
        hidpp::run_test_remote(cli.test_seconds);
        return;
    }

    let screenshot_mode = cli.screenshot_path.is_some();

    let _instance_guard = if !screenshot_mode {
        match platform::acquire_single_instance(true) {
            Some(g) => Some(g),
            None => return,
        }
    } else {
        None
    };

    let mut config = AppConfig::load();
    if cli.preview_clock {
        config.clock_enabled = true;
        if cli.preview_clock_transparent {
            config.clock_transparent_bg = true;
        }
    }
    let monitors = platform::enumerate_monitors();
    if !screenshot_mode {
        let mon_desc: Vec<String> = monitors
            .iter()
            .map(|m| {
                format!(
                    "{}@({},{}) {}x{} {}%{}",
                    m.name,
                    m.left,
                    m.top,
                    m.width,
                    m.height,
                    m.dpi_scale,
                    if m.is_internal { " internal" } else { "" }
                )
            })
            .collect();
        diag::log(&format!(
            "Startup: {} display(s) [{}], target={:?}",
            monitors.len(),
            mon_desc.join("; "),
            config.target_monitor_name
        ));
    }
    let shared = Arc::new(SharedApp::new(config, monitors));

    if !screenshot_mode {
        if let Some(mode) = cli.start_preview {
            if let Ok(mut st) = shared.state.lock() {
                st.preview_until = Some((mode, Instant::now() + Duration::from_secs(4)));
            }
        }

        let shared_hid = Arc::clone(&shared);
        hidpp::start_worker(
            Arc::clone(&shared.stop_requested),
            Arc::clone(&shared.resync_requested),
            Arc::clone(&shared.force_reconnect_requested),
            Arc::clone(&shared.hid_wake),
            move |ev| {
                if let Ok(mut st) = shared_hid.state.lock() {
                    st.apply_remote_event(ev);
                }
                shared_hid.notify_ui();
            },
        );

        platform::start_platform_worker(Arc::clone(&shared));

        #[cfg(target_os = "linux")]
        if platform::is_wayland() {
            let saved_tok = shared
                .state
                .lock()
                .ok()
                .and_then(|st| st.config.wayland_screencast_token.clone());
            if saved_tok.is_some() {
                // Restore previously approved ScreenCast stream silently (zero popup).
                capture::start_wayland_portal_capture(saved_tok, false);
            }
        }
    }

    // On Windows (non-screenshot mode), run the Settings GUI strictly ON DEMAND using
    // `run_and_return: true`. When closed/hidden to the System Tray, the eframe/winit/OpenGL
    // window is completely destroyed and the main thread sleeps on a Condvar at literally 0.0% CPU!
    #[cfg(windows)]
    if !screenshot_mode {
        let mut open_now = cli.start_with_panel;
        let app_icon = load_app_icon().map(Arc::new);

        loop {
            if shared.stop_requested.load(Ordering::Acquire) {
                break;
            }
            if !open_now {
                if let Ok(mut woken) = shared.ui_wake.0.lock() {
                    while !*woken && !shared.stop_requested.load(Ordering::Acquire) {
                        woken = shared
                            .ui_wake
                            .1
                            .wait(woken)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    *woken = false;
                }
                if shared.stop_requested.load(Ordering::Acquire) {
                    break;
                }
                let want_open = shared
                    .state
                    .lock()
                    .map(|mut st| {
                        let req = st.show_settings_requested || st.toggle_settings_requested;
                        st.show_settings_requested = false;
                        st.toggle_settings_requested = false;
                        st.close_settings_requested = false;
                        req
                    })
                    .unwrap_or(false);
                if !want_open {
                    continue;
                }
            }
            open_now = false;

            let mut viewport = egui::ViewportBuilder::default()
                .with_title(SETTINGS_TITLE)
                .with_inner_size(egui::vec2(380.0, 460.0))
                .with_resizable(false)
                .with_visible(true)
                .with_active(true);
            if let Some(icon) = app_icon.as_ref() {
                viewport = viewport.with_icon(Arc::clone(icon));
            }

            let shared_for_app = Arc::clone(&shared);
            shared.settings_open.store(true, Ordering::Release);
            diag::log("Settings window opening");
            let run_result = eframe::run_native(
                SETTINGS_TITLE,
                eframe::NativeOptions {
                    viewport,
                    centered: true,
                    run_and_return: true,
                    ..Default::default()
                },
                Box::new(move |cc: &eframe::CreationContext| {
                    shared_for_app.set_egui_ctx(cc.egui_ctx.clone());
                    Ok(Box::new(SpotlightSettingsApp::new(
                        Arc::clone(&shared_for_app),
                        None,
                        true,
                        None,
                    )))
                }),
            );
            shared.settings_open.store(false, Ordering::Release);
            shared.clear_egui_ctx();
            // Deliver winit Window::drop's queued DESTROY_MSG_ID so the HWND closes immediately.
            platform::pump_current_thread_messages();
            diag::log("Settings window closed -> sleeping in tray");

            if let Err(err) = run_result {
                diag::log(&format!("Settings UI loop error: {}", err));
                // Avoid tight retry loops if GPU/GL init fails
                std::thread::sleep(Duration::from_millis(250));
            }
        }

        diag::log("Clean shutdown");
        shared.stop_requested.store(true, Ordering::Release);
        shared.wake_hid_worker();
        std::thread::sleep(Duration::from_millis(120));
        return;
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(SETTINGS_TITLE)
        .with_inner_size(egui::vec2(395.0, 515.0))
        .with_min_inner_size(egui::vec2(385.0, 505.0))
        .with_resizable(cfg!(not(windows)))
        .with_minimize_button(true)
        .with_visible(true)
        .with_active(!screenshot_mode);
    #[cfg(not(windows))]
    {
        // Match spotlight-pointer.desktop so GNOME Wayland/X11 displays the app icon in the dock.
        viewport = viewport.with_app_id("spotlight-pointer");
    }
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let screenshot_for_app = cli.screenshot_path.clone();
    // On Linux there is no hidden-to-tray loop yet, so keep Settings visible when launched directly.
    let start_panel = cli.start_with_panel || cfg!(not(windows));
    let start_preview = cli.start_preview;
    let shared_for_app = Arc::clone(&shared);
    shared.settings_open.store(true, Ordering::Release);

    let creator = move |cc: &eframe::CreationContext|
        -> Result<Box<dyn eframe::App>, Box<dyn std::error::Error + Send + Sync + 'static>> {
        shared_for_app.set_egui_ctx(cc.egui_ctx.clone());
        Ok(Box::new(SpotlightSettingsApp::new(
            Arc::clone(&shared_for_app),
            screenshot_for_app.clone(),
            start_panel,
            start_preview,
        )))
    };

    let run_result = eframe::run_native(
        SETTINGS_TITLE,
        eframe::NativeOptions {
            viewport,
            centered: true,
            ..Default::default()
        },
        Box::new(creator),
    );

    shared.stop_requested.store(true, Ordering::Release);
    shared.wake_hid_worker();
    #[cfg(target_os = "linux")]
    {
        shared.wake_linux_overlay();
        capture::shutdown_wayland_capture();
    }
    std::thread::sleep(Duration::from_millis(120));

    if let Err(err) = run_result {
        eprintln!("spotlight-pointer: rendering loop failed: {}", err);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_flags() {
        let a = parse_args_from(["--panel", "--screenshot", "out.png"]).unwrap();
        assert!(a.start_with_panel);
        assert_eq!(a.screenshot_path.as_deref(), Some("out.png"));
        assert!(!a.list_devices);

        let b = parse_args_from(["--test-remote", "--test-seconds=15"]).unwrap();
        assert!(b.test_remote);
        assert_eq!(b.test_seconds, Some(15));

        let c = parse_args_from(["--preview-magnifier"]).unwrap();
        assert_eq!(c.start_preview, Some(PointerMode::Magnifier));

        assert!(parse_args_from(["--screenshot"]).is_err());
        assert!(parse_args_from(["--bogus"]).is_err());
    }

    #[test]
    fn pointer_mode_toggles_cleanly() {
        assert_eq!(PointerMode::RedDot.toggled(), PointerMode::Magnifier);
        assert_eq!(PointerMode::Magnifier.toggled(), PointerMode::RedDot);
    }

    #[test]
    fn defaults_are_laser_fuzzy_and_clock_on_primary() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.mode, PointerMode::RedDot);
        assert_eq!(cfg.dot_style, DotStyle::SoftLaser);
        assert!(cfg.clear_on_release);
        assert!(cfg.clock_enabled);
        assert_eq!(cfg.clock_monitor_name, None); // None = Primary Display
        assert_eq!(cfg.last_pointer_pos, (0.5, 0.5));
    }

    #[test]
    fn old_config_json_deserializes_cleanly_and_starts_in_pointer_mode() {
        let legacy =
            r#"{"mode":"Magnifier","dot_radius":24.0,"dot_color":[0,255,0],"magnifier_zoom":2.5}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        // `mode` is skipped on serde so launch always defaults to Laser Pointer!
        assert_eq!(cfg.mode, PointerMode::RedDot);
        assert_eq!(cfg.dot_style, DotStyle::SoftLaser);
        assert_eq!(cfg.dot_radius, 24.0);
        assert_eq!(cfg.magnifier_zoom, 2.5);
        assert!(cfg.clock_enabled);
        assert_eq!(cfg.clock_custom_pos, None);
    }

    #[test]
    fn clock_custom_pos_persists_through_json() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.clock_custom_pos, None);
        cfg.clock_custom_pos = Some((420, 135));
        let json = serde_json::to_string(&cfg).unwrap();
        let loaded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.clock_custom_pos, Some((420, 135)));
    }

    #[test]
    fn clock_time_format_is_valid() {
        let t24 = config::format_local_time(true, true);
        assert_eq!(t24.len(), 8);
        assert_eq!(&t24[2..3], ":");
        assert_eq!(&t24[5..6], ":");

        let t12 = config::format_local_time(false, false);
        assert!(t12.ends_with(" AM") || t12.ends_with(" PM"));
    }

    #[test]
    fn auto_projector_prefers_crestron_over_tv_and_laptop() {
        let laptop = platform::MonitorRect {
            name: "Display 1 (Primary) 2880x1920".into(),
            friendly_name: "".into(),
            left: 0,
            top: 0,
            width: 2880,
            height: 1920,
            is_primary: true,
            is_internal: true,
            dpi_scale: 175,
        };
        let tv = platform::MonitorRect {
            name: "Display 2: LG TV (3840x2160)".into(),
            friendly_name: "LG TV".into(),
            left: 2880,
            top: 0,
            width: 3840,
            height: 2160,
            is_primary: false,
            is_internal: false,
            dpi_scale: 150,
        };
        let crestron = platform::MonitorRect {
            name: "Display 3: Crestron (1920x1080)".into(),
            friendly_name: "Crestron".into(),
            left: 6720,
            top: 0,
            width: 1920,
            height: 1080,
            is_primary: false,
            is_internal: false,
            dpi_scale: 100,
        };

        // 1) Laptop + TV + Crestron -> picks Crestron! Clock stays on Primary laptop!
        let picked = state::choose_auto_projector(&[laptop.clone(), tv.clone(), crestron.clone()]);
        assert_eq!(picked.friendly_name, "Crestron");
        let clk = state::resolve_clock_monitor(&[laptop.clone(), tv.clone(), crestron.clone()], &picked, None);
        assert!(clk.is_primary);

        // 2) Laptop + Samsung TV + Epson PJ -> picks Epson PJ!
        let epson = platform::MonitorRect {
            name: "Display 3: EPSON PJ (1920x1080)".into(),
            friendly_name: "EPSON PJ".into(),
            ..crestron.clone()
        };
        let samsung = platform::MonitorRect {
            name: "Display 2: SAMSUNG (3840x2160)".into(),
            friendly_name: "SAMSUNG".into(),
            ..tv.clone()
        };
        let picked2 = state::choose_auto_projector(&[laptop.clone(), samsung.clone(), epson.clone()]);
        assert_eq!(picked2.friendly_name, "EPSON PJ");

        // 3) Laptop + TV only -> picks TV over built-in laptop!
        let picked3 = state::choose_auto_projector(&[laptop.clone(), tv.clone()]);
        assert_eq!(picked3.friendly_name, "LG TV");

        // 4) Laptop only -> falls back to Primary laptop!
        let picked4 = state::choose_auto_projector(&[laptop.clone()]);
        assert!(picked4.is_primary);
    }

    #[test]
    fn all_displays_clamps_dead_zone_between_mismatched_heights() {
        let laptop = platform::MonitorRect {
            name: "Laptop".into(),
            friendly_name: "".into(),
            left: 0,
            top: 0,
            width: 2880,
            height: 1920,
            is_primary: true,
            is_internal: true,
            dpi_scale: 175,
        };
        let proj = platform::MonitorRect {
            name: "Crestron".into(),
            friendly_name: "Crestron".into(),
            left: 2880,
            top: 0,
            width: 1920,
            height: 1080,
            is_primary: false,
            is_internal: false,
            dpi_scale: 100,
        };
        // Pointing into the bottom-right dead zone below the 1080p projector (x=3500, y=1500)
        // must clamp smoothly onto the bottom edge of the projector (x=3500, y=1076).
        let (cx, cy) = state::clamp_to_monitors(&[laptop, proj], 3500.0, 1500.0);
        assert_eq!(cx, 3500.0);
        assert_eq!(cy, 1076.0);
    }

    #[test]
    fn mutter_wayland_display_state_parses_laptop_and_crestron() {
        let sample = "(uint32 1, [\
            (('eDP-1', 'LGD', '0x05ea', '0x00000000'), [('2880x1920@60.000', 2880, 1920, 60.0, 1.0, [1.0, 2.0], {'is-current': <true>})], {'is-builtin': <true>, 'display-name': <'Built-in display'>}), \
            (('HDMI-1', 'CRN', 'Crestron', '0x00000001'), [('1920x1080@60.000', 1920, 1080, 60.0, 1.0, [1.0], {'is-current': <true>})], {'is-builtin': <false>, 'display-name': <'Crestron'>})\
        ], [\
            (0, 0, 2.0, uint32 0, true, [('eDP-1', 'LGD', '0x05ea', '0x00000000')], {}), \
            (1440, 0, 1.0, uint32 0, false, [('HDMI-1', 'CRN', 'Crestron', '0x00000001')], {})\
        ], {})";
        let mons = platform::parse_mutter_display_state(sample);
        assert_eq!(mons.len(), 2);
        assert!(mons[0].is_primary && mons[0].is_internal);
        assert_eq!(mons[0].dpi_scale, 200);
        assert_eq!(mons[1].friendly_name, "Crestron");
        assert!(!mons[1].is_internal);
        let picked = state::choose_auto_projector(&mons);
        assert_eq!(picked.friendly_name, "Crestron");
    }

    #[test]
    fn mutter_wayland_handles_rotated_and_typed_empty_dicts() {
        let sample = "(uint32 1, [\
            (('eDP-1', 'SHP', '0x14a2', '0x00000000'), [('1920x1080@60.000', 1920, 1080, 60.0, 1.0, [1.0, 1.25], {'is-current': <true>, 'is-preferred': <true>})], {'is-builtin': <true>, 'display-name': <'Built-in display'>}), \
            (('DP-1', 'DEL', 'DELL U2723QE', '0x00000002'), [('3840x2160@60.000', 3840, 2160, 60.0, 1.0, [1.0, 2.0], {'is-current': <true>})], {'is-builtin': <false>, 'display-name': <'DELL U2723QE'>})\
        ], [\
            (0, 0, 1.0, uint32 0, true, [('eDP-1', 'SHP', '0x14a2', '0x00000000')], @a{sv} {}), \
            (1920, 0, 2.0, uint32 1, false, [('DP-1', 'DEL', 'DELL U2723QE', '0x00000002')], @a{sv} {})\
        ], {})";
        let mons = platform::parse_mutter_display_state(sample);
        assert_eq!(mons.len(), 2);
        assert_eq!((mons[0].width, mons[0].height), (1920, 1080));
        // Transform 1 (90° portrait) swaps 3840x2160 -> 2160x3840, divided by 2.0 scale -> 1080x1920
        assert_eq!((mons[1].width, mons[1].height), (1080, 1920));
        assert_eq!(mons[1].dpi_scale, 200);
    }
}
