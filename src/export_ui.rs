//! The Export video window: settings, live preview, and the encode-speed readout.

use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use crate::export::{run, Encoder, Settings, PRESETS};
use crate::theme::colors;
use crate::widgets::{self, button, dropdown, switch, text_field, Kind};

enum Msg {
    Frame { frame: u64, total: u64, speed: f64, preview: Option<egui::ColorImage> },
    Done(Result<(), String>),
}

struct Running {
    rx: crossbeam_channel::Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    frame: u64,
    total: u64,
    speed: f64,
}

#[derive(Default)]
pub struct ExportUi {
    pub open: bool,
    cfg: Settings,
    running: Option<Running>,
    preview: Option<egui::TextureHandle>,
    result: Option<Result<(), String>>,
}

const RESOLUTIONS: [(&str, u32, u32); 4] = [("1280x720", 1280, 720), ("1920x1080", 1920, 1080), ("2560x1440", 2560, 1440), ("3840x2160", 3840, 2160)];

fn encoder_label(e: Encoder) -> &'static str {
    match e { Encoder::X264 => "x264 (CPU)", Encoder::Nvenc => "NVENC (NVIDIA)", Encoder::Qsv => "QSV (Intel)", Encoder::Amf => "AMF (AMD)" }
}

/// What a row is called, and its control beside it.
fn row<R>(ui: &mut egui::Ui, name: &str, more: &str, control: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.horizontal(|ui| {
        let left = ui.cursor().left();
        let r = ui.label(name);
        if !more.is_empty() { r.on_hover_text(more); }
        ui.add_space((left + 176.0 - ui.cursor().left()).max(0.0));
        control(ui)
    }).inner
}

/// A number on a slider, kept to `decimals` places.
fn num(ui: &mut egui::Ui, name: &str, more: &str, value: &mut f32, range: std::ops::RangeInclusive<f64>, log: bool, decimals: usize, show: &dyn Fn(f64) -> String) {
    let mut v = *value as f64;
    if row(ui, name, more, |ui| widgets::slider(ui, &mut v, range, log, name, show)).changed() {
        let ten = 10f64.powi(decimals as i32);
        *value = ((v * ten).round() / ten) as f32;
    }
}

/// A path to type or to choose.
fn file(ui: &mut egui::Ui, name: &str, path: &mut String, hint: &str, more: &str, choose: impl FnOnce() -> Option<std::path::PathBuf>) {
    row(ui, name, "", |ui| {
        let r = text_field(ui, path, hint, None, 206.0);
        if !more.is_empty() { r.on_hover_text(more); }
        if button(ui, None, "Browse", Kind::Normal).clicked() {
            if let Some(p) = choose() { *path = p.to_string_lossy().into_owned(); }
        }
    });
}

impl ExportUi {
    /// Opens the window for the loaded song, starting from the live note speed.
    pub fn show_for(&mut self, song_path: &str, look: &crate::settings::Settings) {
        self.open = true;
        if self.running.is_none() {
            self.cfg.input = song_path.to_owned();
            self.cfg.speed = look.note_speed;
            self.cfg.look = look.clone();
            if self.cfg.output.is_empty() || self.result.is_some() {
                self.cfg.output = std::path::Path::new(song_path).with_extension("mp4").to_string_lossy().into_owned();
            }
            self.result = None;
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let (tx, rx) = crate::player::latest();
        let cancel = Arc::new(AtomicBool::new(false));
        let (cfg, flag, ctx) = (self.cfg.clone(), cancel.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = run(&cfg, |r| {
                // A small nearest-neighbour preview every few frames keeps the render fast.
                let preview = (r.frame % 6 == 1).then(|| {
                    let (w, h) = ((cfg.width & !1) as usize, (cfg.height & !1) as usize);
                    let step = w.div_ceil(480).max(1);
                    let (pw, ph) = (w / step, h / step);
                    let mut pixels = Vec::with_capacity(pw * ph);
                    for y in 0..ph {
                        for x in 0..pw {
                            let i = ((y * step) * w + x * step) * 4;
                            pixels.push(egui::Color32::from_rgb(r.rgba[i], r.rgba[i + 1], r.rgba[i + 2]));
                        }
                    }
                    egui::ColorImage { size: [pw, ph], source_size: egui::vec2(pw as f32, ph as f32), pixels }
                });
                let _ = tx.send(Msg::Frame { frame: r.frame, total: r.total, speed: r.speed, preview });
                ctx.request_repaint();
                !flag.load(Ordering::Relaxed)
            });
            let _ = tx.send(Msg::Done(result));
            ctx.request_repaint();
        });
        self.result = None;
        self.running = Some(Running { rx, cancel, frame: 0, total: 1, speed: 0.0 });
    }

    /// As if an export were running; what stops it.
    #[cfg(test)]
    pub fn pretend_running(&mut self) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        self.running = Some(Running { rx: crate::player::latest().1, cancel: cancel.clone(), frame: 1, total: 100, speed: 1.0 });
        cancel
    }

    pub fn window(&mut self, ctx: &egui::Context) {
        if let Some(run) = &mut self.running {
            let mut done = None;
            while let Ok(m) = run.rx.try_recv() {
                match m {
                    Msg::Frame { frame, total, speed, preview } => {
                        (run.frame, run.total, run.speed) = (frame, total, speed);
                        if let Some(img) = preview {
                            match &mut self.preview {
                                Some(t) => t.set(img, egui::TextureOptions::NEAREST),
                                None => self.preview = Some(ctx.load_texture("export.preview", img, egui::TextureOptions::NEAREST)),
                            }
                        }
                    }
                    Msg::Done(r) => done = Some(r),
                }
            }
            if done.is_some() {
                self.running = None;
                self.result = done;
            }
        }
        if !self.open {
            return;
        }
        let busy = self.running.is_some();
        let mut start = false;
        let esc = busy && ctx.input(|i| i.key_pressed(egui::Key::Escape)); // (too easily pressed to stop a long export)
        let (open, _) = widgets::dialog(ctx, "Export video", 520.0, |ui| {
            let colors = colors(ui.ctx());
            ui.spacing_mut().interact_size.y = widgets::HEIGHT;
            ui.spacing_mut().slider_width = 206.0;
            ui.add_enabled_ui(!busy, |ui| {
                let c = &mut self.cfg;
                file(ui, "Output", &mut c.output, "", "", || rfd::FileDialog::new().add_filter("MP4 video", &["mp4"]).set_file_name("midi.mp4").save_file());
                let now = RESOLUTIONS.iter().position(|r| (r.1, r.2) == (c.width, c.height)).unwrap_or(usize::MAX);
                if let Some(k) = row(ui, "Resolution", "", |ui| dropdown(ui, "Resolution", now, &RESOLUTIONS.map(|r| r.0), 180.0)) {
                    (c.width, c.height) = (RESOLUTIONS[k].1, RESOLUTIONS[k].2);
                }
                let seconds = |v: f64| format!("{} s", (v * 100.0).round() / 100.0);
                let mut fps = c.fps as f32;
                num(ui, "FPS", "", &mut fps, 24.0..=144.0, false, 0, &|v| format!("{v:.0}"));
                c.fps = fps as u32;
                num(ui, "Note speed", "", &mut c.speed, 0.01..=12.0, true, 2, &seconds);
                num(ui, "Delay before first note", "", &mut c.lead, 0.0..=10.0, false, 1, &seconds);
                num(ui, "Delay after last note", "", &mut c.tail, 0.0..=10.0, false, 1, &seconds);
                let encoders = [Encoder::X264, Encoder::Nvenc, Encoder::Qsv, Encoder::Amf];
                let now = encoders.iter().position(|e| *e == c.encoder).unwrap_or(0);
                if let Some(k) = row(ui, "Encoder", "", |ui| dropdown(ui, "Encoder", now, &encoders.map(encoder_label), 180.0)) { c.encoder = encoders[k]; }
                let mut preset = c.preset as f32;
                num(ui, "Speed preset", "", &mut preset, 0.0..=8.0, false, 0, &|v| PRESETS[v.round() as usize].to_owned());
                c.preset = preset as usize;
                let mut quality = c.quality as f32;
                num(ui, "Quality", "Lower is better quality and a bigger file", &mut quality, 10.0..=40.0, false, 0, &|v| format!("{v:.0}"));
                c.quality = quality as u32;
                row(ui, "Song title", "", |ui| switch(ui, &mut c.title, "Song title"));
                row(ui, "Watermark", "\"Rendered with Kimrashi\" at the top. Optional, but appreciated!", |ui| switch(ui, &mut c.watermark, "Watermark"));
                file(ui, "Audio", &mut c.audio, "optional", "Starts at the first note",
                    || rfd::FileDialog::new().add_filter("Audio", &["wav", "flac", "mp3", "ogg", "m4a", "aac"]).pick_file());
                row(ui, "ffmpeg", "", |ui| text_field(ui, &mut c.ffmpeg, "", None, 288.0));
            });
            ui.add_space(10.0);
            match &self.running {
                Some(r) => {
                    let frac = r.frame as f32 / r.total.max(1) as f32;
                    let eta = (r.total - r.frame) as f64 / self.cfg.fps as f64 / r.speed.max(1e-6);
                    let width = ui.available_width();
                    widgets::progress(ui, frac, &format!("{:.0}% · {:.1}x realtime · {} left", frac * 100.0, r.speed, crate::secs(eta)), width);
                    ui.add_space(8.0);
                    if button(ui, None, "Cancel", Kind::Normal).clicked() { r.cancel.store(true, Ordering::Relaxed); }
                }
                None => {
                    match &self.result {
                        Some(Ok(())) => {
                            ui.label(egui::RichText::new("Done! Your video is ready.").color(colors.good));
                            crate::ui::note(ui, "If you share it, a link to Kimrashi in the description would mean a lot. No pressure at all, thanks for using it!", colors.quiet);
                            ui.add_space(6.0);
                        }
                        Some(Err(e)) => {
                            ui.label(egui::RichText::new(e).color(colors.bad));
                            ui.add_space(6.0);
                        }
                        None => {}
                    }
                    ui.horizontal(|ui| {
                        start = ui.add_enabled_ui(!self.cfg.output.is_empty(), |ui| button(ui, None, "Start export", Kind::Main).clicked()).inner;
                        if !matches!(self.result, Some(Ok(()))) { return; }
                        if button(ui, None, "Show in folder", Kind::Normal).clicked() {
                            let path = std::path::absolute(&self.cfg.output).unwrap_or_else(|_| self.cfg.output.clone().into());
                            // Explorer wants /select,"path" with only the path quoted, hence raw_arg.
                            #[cfg(windows)]
                            let _ = std::os::windows::process::CommandExt::raw_arg(
                                &mut std::process::Command::new("explorer"),
                                format!("/select,\"{}\"", path.display()),
                            ).spawn();
                            #[cfg(not(windows))]
                            let _ = std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(&path)).spawn();
                        }
                        let link = format!("https://github.com/{}", crate::update::REPO);
                        if button(ui, None, "Copy GitHub link", Kind::Normal).on_hover_text(&link).clicked() { ui.ctx().copy_text(link.clone()); }
                    });
                }
            }
            if let Some(t) = &self.preview {
                ui.add_space(8.0);
                let w = ui.available_width().min(480.0);
                ui.image((t.id(), egui::vec2(w, w * t.size_vec2().y / t.size_vec2().x)));
            }
        });
        if start {
            self.start(ctx);
        }
        if !open && !esc {
            if let Some(r) = &self.running {
                r.cancel.store(true, Ordering::Relaxed);
            }
            self.open = false;
        }
    }
}
