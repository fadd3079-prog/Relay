use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, CentralPanel, Color32, ColorImage, ComboBox, Frame, Margin, Panel, Pos2, ProgressBar,
    Rect, RichText, ScrollArea, Sense, Slider, Stroke, TextureHandle, TextureOptions, Vec2,
};
use pocketcam_proto::{
    AudioDspMode, CameraLens, Command, FocusMode, MicSource, NORM_COORD_MAX, StreamMode,
    WB_KELVIN_MAX, WB_KELVIN_MIN, ZOOM_X100_MAX, ZOOM_X100_MIN,
};
use tokio::sync::mpsc;

use crate::audio::{
    AudioDeviceInfo, GAIN_DB_MAX, GAIN_DB_MIN, GATE_THRESHOLD_DB_MAX, GATE_THRESHOLD_DB_MIN,
    list_output_devices,
};
use crate::transport::{ConnectionState, SharedAppState, TransportAction, TransportKind};

const FOCUS_RETICLE_TTL: Duration = Duration::from_millis(1200);
const DEFAULT_WIFI_PORT: u16 = 19_877;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPreset {
    P480Fps60,
    P720Fps60,
    P1080Fps30,
    P1080Fps60,
}

impl VideoPreset {
    const ALL: [Self; 4] = [
        Self::P480Fps60,
        Self::P720Fps60,
        Self::P1080Fps30,
        Self::P1080Fps60,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::P480Fps60 => "480p60",
            Self::P720Fps60 => "720p60",
            Self::P1080Fps30 => "1080p30",
            Self::P1080Fps60 => "1080p60",
        }
    }

    pub const fn params(self) -> (u16, u16, u8, u16) {
        match self {
            Self::P480Fps60 => (848, 480, 60, 2500),
            Self::P720Fps60 => (1280, 720, 60, 5000),
            Self::P1080Fps30 => (1920, 1080, 30, 6000),
            Self::P1080Fps60 => (1920, 1080, 60, 9000),
        }
    }
}

/// Converts normalized click position `[0.0..1.0]` inside the rendered video rect into
/// protocol focus coordinates `0..=10000`, compensating for horizontal mirror.
pub fn compute_focus_coords(rel_x: f32, rel_y: f32, mirrored: bool) -> (u16, u16) {
    let x = if mirrored { 1.0 - rel_x } else { rel_x };
    let nx = (x.clamp(0.0, 1.0) * f32::from(NORM_COORD_MAX)).round() as u16;
    let ny = (rel_y.clamp(0.0, 1.0) * f32::from(NORM_COORD_MAX)).round() as u16;
    (nx.min(NORM_COORD_MAX), ny.min(NORM_COORD_MAX))
}

/// Parses `ip:port` or bare `ip` (defaulting to port `19877`).
pub fn parse_wifi_addr(input: &str) -> Option<SocketAddr> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return Some(addr);
    }
    trimmed
        .parse::<std::net::IpAddr>()
        .ok()
        .map(|ip| SocketAddr::new(ip, DEFAULT_WIFI_PORT))
}

pub struct PocketCamApp {
    shared: Arc<SharedAppState>,
    action_tx: mpsc::UnboundedSender<TransportAction>,
    preview_tex: Option<TextureHandle>,
    preview_rgba: Vec<u8>,
    preview_dims: (u32, u32),
    last_gen: u64,
    hud_open: bool,
    auto_adb: bool,
    wifi_input: String,
    lens: CameraLens,
    video_preset: VideoPreset,
    mirror: bool,
    manual_ev: bool,
    ev_step: i8,
    focus_locked: bool,
    focus_reticle: Option<(f32, f32, Instant)>,
    manual_wb: bool,
    wb_kelvin: u16,
    zoom_x100: u16,
    mic_source: MicSource,
    audio_devices: Vec<AudioDeviceInfo>,
    selected_audio_device: Option<String>,
}

impl PocketCamApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared: Arc<SharedAppState>,
        action_tx: mpsc::UnboundedSender<TransportAction>,
    ) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        shared.register_egui_ctx(cc.egui_ctx.clone());

        let audio_devices = list_output_devices().unwrap_or_default();
        let selected_audio_device = shared.audio_device_pref();

        Self {
            shared,
            action_tx,
            preview_tex: None,
            preview_rgba: Vec::with_capacity(1920 * 1080 * 4),
            preview_dims: (0, 0),
            last_gen: 0,
            hud_open: true,
            auto_adb: true,
            wifi_input: format!("192.168.1.100:{DEFAULT_WIFI_PORT}"),
            lens: CameraLens::BackMain,
            video_preset: VideoPreset::P1080Fps30,
            mirror: false,
            manual_ev: false,
            ev_step: 0,
            focus_locked: false,
            focus_reticle: None,
            manual_wb: false,
            wb_kelvin: 5600,
            zoom_x100: ZOOM_X100_MIN,
            mic_source: MicSource::Auto,
            audio_devices,
            selected_audio_device,
        }
    }

    fn send_cmd(&self, cmd: Command) {
        let _ = self.action_tx.send(TransportAction::SendCommand(cmd));
    }

    fn update_preview_texture(&mut self, ctx: &egui::Context) {
        if let Some((frame_gen, w, h)) = self
            .shared
            .take_preview_if_newer(self.last_gen, &mut self.preview_rgba)
        {
            self.last_gen = frame_gen;
            self.preview_dims = (w, h);
            let img =
                ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &self.preview_rgba);
            match &mut self.preview_tex {
                Some(tex) => tex.set(img, TextureOptions::LINEAR),
                None => {
                    self.preview_tex =
                        Some(ctx.load_texture("pocketcam_preview", img, TextureOptions::LINEAR));
                }
            }
        } else if self.shared.preview_generation() == 0 && self.last_gen != 0 {
            self.last_gen = 0;
            self.preview_dims = (0, 0);
            self.preview_tex = None;
        }
    }

    fn draw_top_bar(&mut self, ui: &mut egui::Ui, status: &crate::transport::TransportStatus) {
        Panel::top("top_hud_bar")
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(20, 22, 26))
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Relay");
                    ui.separator();

                    let (badge_text, badge_color) = match &status.connection {
                        ConnectionState::Disconnected => {
                            ("Disconnected".to_owned(), Color32::from_rgb(180, 70, 70))
                        }
                        ConnectionState::Connecting(peer) => (
                            format!("Connecting ({peer})"),
                            Color32::from_rgb(200, 150, 50),
                        ),
                        ConnectionState::Connected { kind, peer } => {
                            let label = match kind {
                                TransportKind::UsbAdb => format!("USB ADB · {peer}"),
                                TransportKind::Wifi => format!("Wi-Fi · {peer}"),
                            };
                            (label, Color32::from_rgb(60, 175, 100))
                        }
                    };
                    ui.colored_label(badge_color, format!("● {badge_text}"));

                    if let Some(ms) = status.latency_ms {
                        ui.separator();
                        ui.label(format!("{ms:.1} ms"));
                    }
                    if status.fps > 0 {
                        ui.separator();
                        ui.label(format!("{} fps", status.fps));
                    }
                    if let Some(backend) = status.decoder_backend {
                        ui.separator();
                        ui.label(backend.label());
                    }
                    if let Some(t) = status.telemetry {
                        ui.separator();
                        ui.label(format!("{}% · {}°C", t.battery_pct, t.temp_celsius));
                    }

                    ui.separator();
                    let mut mode = self.shared.stream_mode();
                    for (m, label) in [
                        (StreamMode::WebcamOnly, "Webcam"),
                        (StreamMode::MicOnly, "Mic"),
                        (StreamMode::Hybrid, "Hybrid"),
                        (StreamMode::Idle, "Idle"),
                    ] {
                        if ui.selectable_value(&mut mode, m, label).clicked() {
                            self.shared.set_stream_mode(m);
                            self.send_cmd(Command::SetStreamMode(m));
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let hud_label = if self.hud_open {
                            "Hide Controls"
                        } else {
                            "Show Controls"
                        };
                        if ui.button(hud_label).clicked() {
                            self.hud_open = !self.hud_open;
                        }
                    });
                });
            });
    }

    fn draw_side_hud(&mut self, ui: &mut egui::Ui, status: &crate::transport::TransportStatus) {
        Panel::right("controls_hud")
            .default_size(290.0)
            .resizable(true)
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(24, 26, 31))
                    .inner_margin(Margin::same(12)),
            )
            .show(ui, |ui| {
                ScrollArea::vertical().show(ui, |ui| {
                    if let Some(err) = &status.last_error {
                        ui.colored_label(Color32::from_rgb(235, 110, 95), err);
                        ui.add_space(6.0);
                    }

                    self.draw_connection_section(ui, status);
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(8.0);
                    self.draw_video_section(ui, status);
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(8.0);
                    self.draw_audio_section(ui, status);
                });
            });
    }

    fn draw_connection_section(
        &mut self,
        ui: &mut egui::Ui,
        status: &crate::transport::TransportStatus,
    ) {
        ui.heading("Connection");
        ui.horizontal(|ui| {
            if ui.checkbox(&mut self.auto_adb, "USB ADB Auto").changed() {
                let _ = self
                    .action_tx
                    .send(TransportAction::SetAutoAdb(self.auto_adb));
            }
            if !matches!(status.connection, ConnectionState::Disconnected)
                && ui.button("Disconnect").clicked()
            {
                let _ = self.action_tx.send(TransportAction::Disconnect);
            }
        });

        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut self.wifi_input);
            if ui.button("Connect").clicked()
                && let Some(addr) = parse_wifi_addr(&self.wifi_input)
            {
                let _ = self.action_tx.send(TransportAction::ConnectWifi {
                    addr,
                    label: addr.to_string(),
                });
            }
        });

        let mdns = self.shared.mdns_snapshot();
        if !mdns.is_empty() {
            ui.label(RichText::new("Discovered on LAN:").small().weak());
            for dev in mdns {
                let text = format!("{} ({}:{})", dev.display_name, dev.addr, dev.port);
                if ui.button(text).clicked() {
                    let _ = self.action_tx.send(TransportAction::ConnectWifi {
                        addr: SocketAddr::new(dev.addr, dev.port),
                        label: dev.display_name,
                    });
                }
            }
        }
    }

    fn draw_video_section(
        &mut self,
        ui: &mut egui::Ui,
        status: &crate::transport::TransportStatus,
    ) {
        let mode = self.shared.stream_mode();
        ui.heading("Video");
        ui.add_enabled_ui(mode.uses_camera(), |ui| {
            ui.horizontal(|ui| {
                if ui.button("Switch Cam").clicked() {
                    self.lens = match self.lens {
                        CameraLens::BackMain => CameraLens::Front,
                        CameraLens::Front => CameraLens::BackMain,
                    };
                    self.send_cmd(Command::SwitchCamera(self.lens));
                }

                if ui.toggle_value(&mut self.mirror, "Mirror").changed() {
                    self.shared.mirror.store(self.mirror, Ordering::Relaxed);
                    let _ = self.action_tx.send(TransportAction::SetMirror(self.mirror));
                }
            });

            ComboBox::from_label("Quality")
                .selected_text(self.video_preset.label())
                .show_ui(ui, |ui| {
                    for preset in VideoPreset::ALL {
                        if ui
                            .selectable_value(&mut self.video_preset, preset, preset.label())
                            .clicked()
                        {
                            let (width, height, fps, bitrate_kbps) = preset.params();
                            self.send_cmd(Command::SetVideoConfig {
                                width,
                                height,
                                fps,
                                bitrate_kbps,
                            });
                        }
                    }
                });

            let (min_ev, max_ev, max_zoom) = status
                .telemetry
                .map(|t| (t.min_ev, t.max_ev, t.max_zoom_x100.min(ZOOM_X100_MAX)))
                .unwrap_or((-12, 12, ZOOM_X100_MAX));

            ui.horizontal(|ui| {
                let label = if self.manual_ev {
                    "EV: Manual"
                } else {
                    "EV: Auto"
                };
                if ui.toggle_value(&mut self.manual_ev, label).changed() {
                    self.send_cmd(Command::SetExposureMode {
                        is_manual: self.manual_ev,
                        ev_step: self.ev_step.clamp(min_ev, max_ev),
                    });
                }
            });
            ui.add_enabled_ui(self.manual_ev, |ui| {
                let mut ev = self.ev_step.clamp(min_ev, max_ev);
                if ui
                    .add(Slider::new(&mut ev, min_ev..=max_ev).text("EV"))
                    .changed()
                {
                    self.ev_step = ev;
                    self.send_cmd(Command::SetExposureMode {
                        is_manual: true,
                        ev_step: ev,
                    });
                }
            });

            ui.horizontal(|ui| {
                if ui
                    .toggle_value(&mut self.focus_locked, "Focus Lock")
                    .changed()
                {
                    let focus_mode = if self.focus_locked {
                        FocusMode::LockCurrent
                    } else {
                        FocusMode::ContinuousAuto
                    };
                    self.send_cmd(Command::SetFocus {
                        mode: focus_mode,
                        norm_x: 5000,
                        norm_y: 5000,
                    });
                }
                if ui.button("Auto AF").clicked() {
                    self.focus_locked = false;
                    self.send_cmd(Command::SetFocus {
                        mode: FocusMode::ContinuousAuto,
                        norm_x: 5000,
                        norm_y: 5000,
                    });
                }
            });

            ui.horizontal(|ui| {
                let wb_label = if self.manual_wb {
                    "WB: Manual"
                } else {
                    "WB: Auto"
                };
                if ui.toggle_value(&mut self.manual_wb, wb_label).changed() {
                    self.send_cmd(Command::SetWhiteBalance {
                        is_manual: self.manual_wb,
                        kelvin: self.wb_kelvin,
                    });
                }
            });
            ui.add_enabled_ui(self.manual_wb, |ui| {
                if ui
                    .add(
                        Slider::new(&mut self.wb_kelvin, WB_KELVIN_MIN..=WB_KELVIN_MAX)
                            .suffix(" K")
                            .text("Temp"),
                    )
                    .changed()
                {
                    self.send_cmd(Command::SetWhiteBalance {
                        is_manual: true,
                        kelvin: self.wb_kelvin,
                    });
                }
            });

            let max_z = max_zoom.max(ZOOM_X100_MIN);
            let mut zoom_f = f32::from(self.zoom_x100.clamp(ZOOM_X100_MIN, max_z)) / 100.0;
            if ui
                .add(
                    Slider::new(&mut zoom_f, 1.0..=(f32::from(max_z) / 100.0))
                        .suffix("x")
                        .text("Zoom"),
                )
                .changed()
            {
                let z = (zoom_f * 100.0).round() as u16;
                self.zoom_x100 = z.clamp(ZOOM_X100_MIN, max_z);
                self.send_cmd(Command::SetZoom {
                    zoom_ratio_x100: self.zoom_x100,
                });
            }
        });
    }

    fn draw_audio_section(
        &mut self,
        ui: &mut egui::Ui,
        status: &crate::transport::TransportStatus,
    ) {
        let mode = self.shared.stream_mode();
        ui.heading("Audio");
        ui.add_enabled_ui(mode.uses_mic(), |ui| {
            let controls = Arc::clone(&self.shared.audio_controls);
            let mut muted = controls.is_muted();
            let mut dsp_mode = controls.dsp_mode();
            let mut gain_db = controls.gain_db();
            let mut gate_db = controls.gate_threshold_db();

            ui.horizontal(|ui| {
                if ui.toggle_value(&mut muted, "Mute").changed() {
                    controls.set_muted(muted);
                }
                for (m, label) in [
                    (AudioDspMode::Raw, "Raw"),
                    (AudioDspMode::Clean, "Clean"),
                    (AudioDspMode::Studio, "Studio"),
                ] {
                    if ui.selectable_value(&mut dsp_mode, m, label).clicked() {
                        controls.set_dsp_mode(m);
                    }
                }
            });

            let mic_label = match self.mic_source {
                MicSource::Auto => "Auto",
                MicSource::BottomMainMic => "Bottom",
                MicSource::TopSecondaryMic => "Top",
            };
            let mut next_mic = None;
            ComboBox::from_label("Phone Mic")
                .selected_text(mic_label)
                .show_ui(ui, |ui| {
                    for (src, label) in [
                        (MicSource::Auto, "Auto"),
                        (MicSource::BottomMainMic, "Bottom"),
                        (MicSource::TopSecondaryMic, "Top"),
                    ] {
                        if ui
                            .selectable_value(&mut self.mic_source, src, label)
                            .clicked()
                        {
                            next_mic = Some(src);
                        }
                    }
                });
            if let Some(src) = next_mic {
                self.send_cmd(Command::SetMicSource(src));
            }

            let current_out = self
                .selected_audio_device
                .as_deref()
                .or(status.active_audio_device.as_deref())
                .unwrap_or("Auto (Virtual Cable)")
                .to_owned();
            ui.horizontal(|ui| {
                ComboBox::from_label("Output")
                    .selected_text(current_out)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(
                                self.selected_audio_device.is_none(),
                                "Auto (Virtual)",
                            )
                            .clicked()
                        {
                            self.selected_audio_device = None;
                            let _ = self
                                .action_tx
                                .send(TransportAction::SetAudioOutputDevice(None));
                        }
                        for dev in &self.audio_devices {
                            let label = if dev.is_virtual_hint {
                                format!("★ {}", dev.name)
                            } else {
                                dev.name.clone()
                            };
                            let selected =
                                self.selected_audio_device.as_deref() == Some(dev.name.as_str());
                            if ui.selectable_label(selected, label).clicked() {
                                self.selected_audio_device = Some(dev.name.clone());
                                let _ = self.action_tx.send(TransportAction::SetAudioOutputDevice(
                                    Some(dev.name.clone()),
                                ));
                            }
                        }
                    });
                if ui.small_button("↻").clicked() {
                    self.audio_devices = list_output_devices().unwrap_or_default();
                }
            });

            if ui
                .add(
                    Slider::new(&mut gain_db, GAIN_DB_MIN..=GAIN_DB_MAX)
                        .suffix(" dB")
                        .text("Gain"),
                )
                .changed()
            {
                controls.set_gain_db(gain_db);
            }

            ui.add_enabled_ui(dsp_mode == AudioDspMode::Studio, |ui| {
                if ui
                    .add(
                        Slider::new(&mut gate_db, GATE_THRESHOLD_DB_MIN..=GATE_THRESHOLD_DB_MAX)
                            .suffix(" dB")
                            .text("Gate"),
                    )
                    .changed()
                {
                    controls.set_gate_threshold_db(gate_db);
                }
            });

            let peak = controls.peak_vu();
            let bar_color = if peak > 0.88 {
                Color32::from_rgb(220, 75, 70)
            } else {
                Color32::from_rgb(70, 195, 115)
            };
            ui.add(
                ProgressBar::new(peak)
                    .desired_width(ui.available_width())
                    .fill(bar_color)
                    .text(format!("VU {:>3}%", (peak * 100.0).round() as u32)),
            );
        });
    }

    fn draw_preview_pane(&mut self, ui: &mut egui::Ui, status: &crate::transport::TransportStatus) {
        CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(Color32::from_rgb(12, 13, 16))
                    .inner_margin(Margin::same(8)),
            )
            .show(ui, |ui| {
                let mode = self.shared.stream_mode();
                if !mode.uses_camera() {
                    ui.centered_and_justified(|ui| {
                        let msg = if mode == StreamMode::MicOnly {
                            "Mic-Only Mode Active (Camera Off)"
                        } else {
                            "Stream Idle"
                        };
                        ui.label(RichText::new(msg).size(18.0).weak());
                    });
                    return;
                }

                let Some(tex_id) = self.preview_tex.as_ref().map(|t| t.id()) else {
                    ui.centered_and_justified(|ui| {
                        let hint = match &status.connection {
                            ConnectionState::Disconnected => {
                                "Waiting for USB ADB or Wi-Fi device..."
                            }
                            ConnectionState::Connecting(_) => "Connecting to phone...",
                            ConnectionState::Connected { .. } => {
                                "Waiting for first video keyframe..."
                            }
                        };
                        ui.label(RichText::new(hint).size(16.0).weak());
                    });
                    return;
                };

                let avail = ui.available_size();
                let (vw, vh) = self.preview_dims;
                let aspect = if vh > 0 {
                    vw as f32 / vh as f32
                } else {
                    16.0 / 9.0
                };
                let fit_w = avail.x.min(avail.y * aspect).max(1.0);
                let fit_h = (fit_w / aspect).max(1.0);
                let size = Vec2::new(fit_w, fit_h);

                let uv = if self.mirror {
                    Rect::from_min_max(Pos2::new(1.0, 0.0), Pos2::new(0.0, 1.0))
                } else {
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))
                };

                ui.centered_and_justified(|ui| {
                    let img = egui::Image::new((tex_id, size))
                        .uv(uv)
                        .sense(Sense::click());
                    let resp = ui.add(img);
                    if resp.clicked()
                        && let Some(pos) = resp.interact_pointer_pos()
                    {
                        let rect = resp.rect;
                        let rel_x = ((pos.x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
                        let rel_y = ((pos.y - rect.min.y) / rect.height()).clamp(0.0, 1.0);
                        let (norm_x, norm_y) = compute_focus_coords(rel_x, rel_y, self.mirror);
                        self.focus_locked = false;
                        self.focus_reticle = Some((rel_x, rel_y, Instant::now()));
                        self.send_cmd(Command::SetFocus {
                            mode: FocusMode::TouchTrigger,
                            norm_x,
                            norm_y,
                        });
                    }

                    if let Some((rx, ry, at)) = self.focus_reticle {
                        if at.elapsed() < FOCUS_RETICLE_TTL {
                            let center = Pos2::new(
                                resp.rect.min.x + rx * resp.rect.width(),
                                resp.rect.min.y + ry * resp.rect.height(),
                            );
                            ui.painter().circle_stroke(
                                center,
                                18.0,
                                Stroke::new(2.0, Color32::from_rgb(250, 210, 75)),
                            );
                            ui.ctx().request_repaint_after(Duration::from_millis(50));
                        } else {
                            self.focus_reticle = None;
                        }
                    }
                });
            });
    }
}

impl eframe::App for PocketCamApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.update_preview_texture(&ctx);

        let status = self.shared.status_snapshot();
        if self.shared.stream_mode().uses_mic()
            && matches!(status.connection, ConnectionState::Connected { .. })
        {
            ctx.request_repaint_after(Duration::from_millis(33));
        }

        self.draw_top_bar(ui, &status);
        if self.hud_open {
            self.draw_side_hud(ui, &status);
        }
        self.draw_preview_pane(ui, &status);
    }

    fn on_exit(&mut self) {
        let _ = self.action_tx.send(TransportAction::Disconnect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_coords_compensate_mirror_and_clamp() {
        assert_eq!(compute_focus_coords(0.25, 0.5, false), (2500, 5000));
        assert_eq!(compute_focus_coords(0.25, 0.5, true), (7500, 5000));
        assert_eq!(compute_focus_coords(-1.0, 2.0, false), (0, NORM_COORD_MAX));
    }

    #[test]
    fn wifi_addr_parser_supports_default_port() {
        assert_eq!(
            parse_wifi_addr("192.168.1.42"),
            Some("192.168.1.42:19877".parse().unwrap())
        );
        assert_eq!(
            parse_wifi_addr("192.168.1.42:22000"),
            Some("192.168.1.42:22000".parse().unwrap())
        );
        assert_eq!(parse_wifi_addr("not-an-ip"), None);
    }
}
