//! The whole interface without a window: tests press keys and buttons in it, and `ui_shots` makes pictures.

use crate::{gpu, AppState, PlayerCommand, Settings};
use eframe::{egui::{self, pos2, vec2, Event, Key, Modifiers, PointerButton, Pos2, Rect}, egui_wgpu, wgpu, App};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub struct Hand {
    pub ctx: egui::Context,
    pub app: AppState,
    /// What would have gone to the player's thread.
    pub sent: crossbeam_channel::Receiver<PlayerCommand>,
    /// What the player's thread would tell the interface.
    pub telemetry: crate::player::Latest<crate::PlayerTelemetry>,
    /// What the interface told the window, and the mouse's cursor after the last frame.
    pub commands: Vec<egui::ViewportCommand>,
    pub cursor: egui::CursorIcon,
    /// What the window says of itself.
    pub fullscreen: Option<bool>,
    frame: eframe::Frame,
    size: egui::Vec2,
    scale: f32,
    time: f64,
    mouse: Pos2,
    /// The last frame's shapes, and the textures' changes since they were last drawn.
    shapes: Vec<egui::epaint::ClippedShape>,
    textures: egui::TexturesDelta,
}

impl Hand {
    pub fn new(cfg: Settings, size: (f32, f32), scale: f32) -> Self {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::cjk::definitions(false));
        cfg.ui_theme.apply(&ctx);
        let (cmd_tx, sent) = crossbeam_channel::unbounded();
        let outputs = ["KDMAPI (OmniMIDI.dll)", "Microsoft GS Wavetable Synth"].map(|n| (crate::output::OutputChoice::Kdmapi, n.to_owned())).to_vec();
        let (telemetry, told) = crate::player::latest();
        let app = AppState::new(cfg, outputs, 0, told, cmd_tx, Default::default(), Arc::new(crate::PlaybackClock::new()));
        let mut hand = Self { ctx, app, sent, telemetry, commands: vec![], cursor: Default::default(), fullscreen: None, frame: eframe::Frame::_new_kittest(), size: size.into(), scale, time: 0.0, mouse: pos2(-9.0, -9.0),
            shapes: vec![], textures: Default::default() };
        for _ in 0..3 { hand.run(vec![]); }
        hand
    }

    pub fn run(&mut self, events: Vec<Event>) { self.frame(egui::RawInput { events, ..Default::default() }); }

    /// A frame with `input`, which needs no time and no window.
    fn frame(&mut self, input: egui::RawInput) {
        self.time += 1.0 / 60.0;
        let mut input = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)), time: Some(self.time), ..input };
        let window = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
        (window.native_pixels_per_point, window.fullscreen) = (Some(self.scale), self.fullscreen);
        let out = self.ctx.run(input, |ctx| self.app.update(ctx, &mut self.frame));
        self.textures.append(out.textures_delta);
        self.shapes = out.shapes;
        self.cursor = out.platform_output.cursor_icon;
        self.commands.extend(out.viewport_output.into_values().flat_map(|v| v.commands));
    }

    fn rest(&mut self) { for _ in 0..12 { self.run(vec![]); } }

    /// So many seconds go by for the interface, not for what it waits for.
    pub fn seconds(&mut self, s: f32) { for _ in 0..(s * 60.0).round() as usize { self.run(vec![]); } }

    pub fn until(&mut self, done: impl Fn(&AppState) -> bool) {
        for _ in 0..3000 {
            if done(&self.app) { return; }
            self.run(vec![]);
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("it never happens");
    }

    /// Files and folders let go over the window.
    pub fn drop_files(&mut self, paths: &[&std::path::Path]) {
        let dropped_files = paths.iter().map(|p| egui::DroppedFile { path: Some(p.to_path_buf()), ..Default::default() }).collect();
        self.frame(egui::RawInput { dropped_files, ..Default::default() });
    }

    pub fn press(&mut self, key: Key, modifiers: Modifiers) {
        for pressed in [true, false] { self.run(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }]); }
        self.run(vec![]);
    }

    pub fn resize(&mut self, w: f32, h: f32) { self.size = vec2(w, h); self.rest(); }

    pub fn drag(&mut self, from: Pos2, to: Pos2) {
        self.to(from.x, from.y);
        self.button(true);
        for k in 1..=10 { let at = from.lerp(to, k as f32 / 10.0); self.to(at.x, at.y); }
        self.button(false);
        self.rest();
    }

    /// How many texts on screen have `s` in them.
    pub fn count(&self, s: &str) -> usize {
        fn texts(shape: &egui::Shape, s: &str) -> usize {
            match shape {
                egui::Shape::Text(t) => t.galley.text().contains(s) as usize,
                egui::Shape::Vec(v) => v.iter().map(|x| texts(x, s)).sum(),
                _ => 0,
            }
        }
        self.shapes.iter().map(|c| texts(&c.shape, s)).sum()
    }

    pub fn to(&mut self, x: f32, y: f32) {
        self.mouse = pos2(x, y);
        self.run(vec![Event::PointerMoved(self.mouse)]);
    }

    fn button(&mut self, pressed: bool) {
        self.run(vec![Event::PointerButton { pos: self.mouse, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }]);
    }

    pub fn click(&mut self, x: f32, y: f32) {
        self.to(x, y);
        self.button(true);
        self.button(false);
        self.rest();
    }

    /// Where the text `s` is on screen (the first of them, from the top bar on).
    pub fn find(&self, s: &str) -> Option<Pos2> { self.find_below(s, 0.0) }

    pub fn find_below(&self, s: &str, y: f32) -> Option<Pos2> {
        fn look(shape: &egui::Shape, s: &str) -> Option<Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == s => Some(t.pos + t.galley.rect.center().to_vec2()),
                egui::Shape::Vec(v) => v.iter().find_map(|x| look(x, s)),
                _ => None,
            }
        }
        self.shapes.iter().filter_map(|c| look(&c.shape, s).filter(|p| c.clip_rect.contains(*p) && p.y > y)).next()
    }

    /// Clicks the text `s`.
    pub fn click_on(&mut self, s: &str) {
        let at = self.find(s).unwrap_or_else(|| panic!("no \"{s}\" to click"));
        self.click(at.x, at.y);
    }

    pub fn type_text(&mut self, text: &str) {
        self.run(vec![Event::Text(text.to_owned())]);
        self.rest();
    }

    /// The "..." button: left of the settings', which is left of the window's own three (or of a small gap).
    pub fn more(&self) -> Pos2 {
        let end = self.size.x - if crate::chrome::OWN_TITLE_BAR { 132.0 } else { 10.0 };
        pos2(end - 97.0, 23.0)
    }

    /// Opens a dialog as if it had something to say (Diagnose really reads `file`).
    fn show(&mut self, what: &str, file: &str) {
        let (app, ctx) = (&mut self.app, self.ctx.clone());
        match what {
            "update" | "downloading" | "failed" => app.updater.pretend(what),
            "export" => app.export.show_for("song.mid", &app.cfg.clone()),
            "archive" => app.choosing = Some(("songs.zip".into(), (0..300).map(|k| (format!("folder/a rather long name of a song in the archive, number {k}.mid"), k * 90_000 + 700)).collect())),
            "diagnose" => app.diagnose_file(&ctx, file.into()),
            "benchmark" | "score" => app.benchmark = Some(crate::BenchRun { rx: crossbeam_channel::never(), step: 3, name: "Loading".into(), started: std::time::Instant::now(),
                report: (what == "score").then(|| crate::benchmark::Report { cpu: "A processor".into(), threads: 16, ram_gb: 32.0, score: 1234.0, secs: 92.0,
                    tests: crate::benchmark::REFERENCE.iter().map(|_| crate::benchmark::TestResult { name: "Parse a black MIDI", unit: "M notes/s", rate: 12.34, points: 1200.0 }).collect() }) }),
            _ => panic!("no dialog {what}"),
        }
        self.rest();
    }

    /// One of the steps of `ui_shots`.
    fn step(&mut self, step: &str, shots: &Shots) {
        let (what, rest) = step.split_once(':').unwrap_or((step, ""));
        let n: Vec<f32> = rest.split([':', 'x']).filter_map(|v| v.parse().ok()).collect();
        match what {
            "shot" => shots.save(self, rest),
            "move" => { self.to(n[0], n[1]); for _ in 0..60 { self.run(vec![]); } }
            "click" if n.len() == 2 => self.click(n[0], n[1]),
            "click" => self.click_on(rest),
            "drag" => self.drag(pos2(n[0], n[1]), pos2(n[2], n[3])),
            "wheel" => {
                self.to(n[0], n[1]);
                self.run(vec![Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: vec2(0.0, n[2]), modifiers: Modifiers::NONE }]);
                for _ in 0..40 { self.run(vec![]); }
            }
            "key" => { let (key, m) = rest.strip_prefix("ctrl+").map_or((rest, Modifiers::NONE), |k| (k, Modifiers::COMMAND)); self.press(Key::from_name(key).expect(key), m); }
            "text" => self.type_text(rest),
            "show" => self.show(rest, ""),
            "diagnose" => self.show(what, rest),
            // What the interface takes of the processor, without the notes' drawing.
            "time" => {
                let mut took: Vec<f64> = (0..1500).map(|_| {
                    let start = std::time::Instant::now();
                    self.run(vec![]);
                    self.ctx.tessellate(self.shapes.clone(), self.scale);
                    start.elapsed().as_secs_f64() * 1e3
                }).collect();
                took.sort_by(f64::total_cmp);
                println!("time {rest}: median {:.3} ms, 99% under {:.3} ms", took[750], took[1485]);
            }
            "size" => self.resize(n[0], n[1]),
            "open" => {
                self.app.open_paths(vec![rest.into()], false);
                self.until(|app| app.loading.is_none() && app.looking.is_empty());
            }
            "wait" => for _ in 0..(n[0] * 60.0) as usize { self.run(vec![]); std::thread::sleep(Duration::from_millis(16)); },
            _ => panic!("unknown step {step}"),
        }
    }
}

/// A GPU to draw the frames with, notes and all.
struct Shots { state: egui_wgpu::RenderState, folder: std::path::PathBuf }

impl Shots {
    fn new(folder: &str) -> Self {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends: gpu::backends(Default::default()), ..Default::default() });
        let adapter = gpu::pollster_block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) = gpu::pollster_block_on(adapter.request_device(&wgpu::DeviceDescriptor { required_limits: adapter.limits(), ..Default::default() })).unwrap();
        let target_format = wgpu::TextureFormat::Rgba8Unorm;
        let renderer = egui_wgpu::Renderer::new(&device, target_format, Some(gpu::DEPTH_FORMAT), 1, true);
        std::fs::create_dir_all(folder).unwrap();
        Self { state: egui_wgpu::RenderState { adapter, available_adapters: vec![], device, queue, target_format, renderer: Arc::new(egui::mutex::RwLock::new(renderer)) },
            folder: folder.into() }
    }

    fn save(&self, hand: &mut Hand, name: &str) {
        let (w, h, data) = self.pixels(hand);
        let mut png = png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(self.folder.join(format!("{name}.png"))).unwrap()), w, h);
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.write_header().unwrap().write_image_data(&data).unwrap();
    }

    /// The next frame gets as far as a window's does that has no picture to draw on: prepared, never submitted.
    fn lose(&self, hand: &mut Hand) {
        let (device, queue) = (&self.state.device, &self.state.queue);
        let size_in_pixels = [hand.size.x, hand.size.y].map(|v| (v * hand.scale).round() as u32);
        let jobs = hand.ctx.tessellate(std::mem::take(&mut hand.shapes), hand.scale);
        let mut r = self.state.renderer.write();
        for (id, delta) in &std::mem::take(&mut hand.textures).set { r.update_texture(device, queue, *id, delta); }
        let mut encoder = device.create_command_encoder(&Default::default());
        r.update_buffers(device, queue, &mut encoder, &jobs, &egui_wgpu::ScreenDescriptor { size_in_pixels, pixels_per_point: hand.scale });
        drop(r);
        hand.run(vec![]);
    }

    /// The last frame's picture: width, height and RGBA.
    fn pixels(&self, hand: &mut Hand) -> (u32, u32, Vec<u8>) {
        let (device, queue) = (&self.state.device, &self.state.queue);
        let [w, h] = [hand.size.x, hand.size.y].map(|v| (v * hand.scale).round() as u32);
        let jobs = hand.ctx.tessellate(std::mem::take(&mut hand.shapes), hand.scale);
        let textures = std::mem::take(&mut hand.textures);
        let screen = egui_wgpu::ScreenDescriptor { size_in_pixels: [w, h], pixels_per_point: hand.scale };
        let texture = |format, usage| device.create_texture(&wgpu::TextureDescriptor { label: None, size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2, format, usage, view_formats: &[] });
        let color = texture(self.state.target_format, wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC);
        let depth = texture(gpu::DEPTH_FORMAT, wgpu::TextureUsages::RENDER_ATTACHMENT);
        let (color_view, depth_view) = (color.create_view(&Default::default()), depth.create_view(&Default::default()));
        let mut r = self.state.renderer.write();
        for (id, delta) in &textures.set { r.update_texture(device, queue, *id, delta); }
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut first = r.update_buffers(device, queue, &mut encoder, &jobs, &screen);
        {
            let [red, green, blue, a] = hand.app.clear_color(&hand.ctx.style().visuals).map(f64::from);
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &color_view, resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color { r: red, g: green, b: blue, a }), store: wgpu::StoreOp::Store } })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment { view: &depth_view,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Discard }), stencil_ops: None }),
                ..Default::default()
            }).forget_lifetime();
            r.render(&mut pass, &jobs, &screen);
        }
        let stride = (w * 4).div_ceil(256) * 256;
        let back = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (stride * h) as u64, mapped_at_creation: false,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ });
        encoder.copy_texture_to_buffer(color.as_image_copy(), wgpu::TexelCopyBufferInfo { buffer: &back,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: None } }, color.size());
        first.push(encoder.finish());
        queue.submit(first);
        for id in &textures.free { r.free_texture(id); }
        back.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
        device.poll(wgpu::PollType::Wait).unwrap();
        let data: Vec<u8> = back.slice(..).get_mapped_range().chunks(stride as usize).flat_map(|row| row[..w as usize * 4].iter().copied()).collect();
        drop(r);
        hand.run(vec![]); // (its shapes are gone)
        (w, h, data)
    }
}

/// A MIDI of so many notes, one after the other.
pub fn song_file(dir: &Path, name: &str, notes: u8) -> PathBuf {
    let mut midi = b"MThd\0\0\0\x06\0\0\0\x01\x01\xe0MTrk".to_vec();
    let mut body = Vec::new();
    for k in 0..notes { body.extend_from_slice(&[0, 0x90, 40 + k, 100, 0x81, 0x70, 0x80, 40 + k, 0]); }
    body.extend_from_slice(&[0, 0xff, 0x2f, 0]);
    midi.extend_from_slice(&(body.len() as u32).to_be_bytes());
    midi.extend_from_slice(&body);
    let path = dir.join(name);
    std::fs::write(&path, midi).unwrap();
    path
}

/// A folder of songs that goes when the test is over.
pub struct Songs(pub PathBuf);

impl Songs {
    pub fn new(test: &str, names: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("kimrashi_{test}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (k, name) in names.iter().enumerate() { song_file(&dir, name, 10 + k as u8); }
        Self(dir)
    }

    /// Drops these on a new window and waits until one of them plays.
    pub fn play(&self, names: &[&str]) -> Hand {
        let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
        self.drop_on(&mut hand, names);
        hand.until(|app| app.current_song.is_some());
        hand
    }

    pub fn drop_on(&self, hand: &mut Hand, names: &[&str]) {
        let paths: Vec<PathBuf> = names.iter().map(|n| self.0.join(n)).collect();
        hand.drop_files(&paths.iter().map(|p| p.as_path()).collect::<Vec<_>>());
    }
}

impl Drop for Songs { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

/// The file name of what plays.
pub fn playing(app: &AppState) -> String {
    app.current_song.as_ref().map_or(String::new(), |s| Path::new(&s.data.path).file_name().unwrap().to_string_lossy().into_owned())
}

fn at_the_end(path: String, duration_us: u64) -> crate::PlayerTelemetry {
    crate::PlayerTelemetry { midi_path: path, duration_us, playback_time_us: duration_us, is_playing: false, ..Default::default() }
}

/// The player says that the song has played to its end; the frame that hears of it.
pub fn end(hand: &mut Hand) {
    let song = hand.app.current_song.as_ref().unwrap().data.clone();
    hand.telemetry.send(at_the_end(song.path.clone(), song.tempo.duration_us())).unwrap();
    drop(song);
    hand.run(vec![]);
}

#[test]
fn dropped_files_play_one_after_another() {
    let songs = Songs::new("one_after_another", &["10.mid", "2.mid"]);
    let mut hand = songs.play(&["10.mid", "2.mid"]);
    assert_eq!((playing(&hand.app), hand.app.queue.current()), ("2.mid".into(), Some(0)));
    assert_eq!(hand.app.queue.songs()[0].facts.map(|f| f.0), Some(11));
    let first = Arc::downgrade(&hand.app.current_song.as_ref().unwrap().data);
    end(&mut hand);
    assert!(hand.app.current_song.is_none() && hand.app.loading.is_some(), "the finished song goes before the next is read");
    while hand.sent.try_recv().is_ok() {} // (what was sent to the player holds it here)
    // (the threads that read it and draw it let go of it in their own time)
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while first.upgrade().is_some() && std::time::Instant::now() < until { std::thread::sleep(std::time::Duration::from_millis(1)); }
    assert!(first.upgrade().is_none());
    assert!(hand.find("Drop a MIDI file here").is_none());
    hand.until(|app| app.current_song.is_some());
    assert_eq!((playing(&hand.app), hand.app.queue.current()), ("10.mid".into(), Some(1)));
    end(&mut hand);
    hand.seconds(5.0);
    assert!(playing(&hand.app) == "10.mid" && hand.app.loading.is_none());
}

#[test]
fn a_late_end_of_another_song_skips_nothing() {
    let songs = Songs::new("late_end", &["1.mid", "2.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid"]);
    hand.telemetry.send(at_the_end("old.mid".into(), 1_000_000)).unwrap();
    hand.run(vec![]);
    assert!(playing(&hand.app) == "1.mid" && hand.app.loading.is_none());
}

#[test]
fn a_pause_at_the_end_is_not_an_end() {
    let songs = Songs::new("pause", &["1.mid"]);
    let song = songs.play(&["1.mid"]).app.current_song.take().unwrap().data;
    let us = song.tempo.duration_us();
    let t = at_the_end(song.path.clone(), us);
    assert!(crate::has_ended(true, &t, &song));
    assert!(!crate::has_ended(false, &t, &song));
    assert!(!crate::has_ended(true, &crate::PlayerTelemetry { playback_time_us: us - 1, ..t.clone() }, &song));
    assert!(!crate::has_ended(true, &crate::PlayerTelemetry { is_playing: true, ..t }, &song));
}

#[test]
fn a_broken_song_is_shown_and_passed_over() {
    let songs = Songs::new("broken", &["2.mid"]);
    std::fs::write(songs.0.join("1.mid"), b"nonsense").unwrap();
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    songs.drop_on(&mut hand, &["1.mid", "2.mid"]);
    hand.until(|app| app.message.is_some());
    assert!(hand.app.message.as_ref().unwrap().text.contains("1.mid") && hand.app.queue.songs()[0].broken);
    hand.seconds(2.9);
    assert!(hand.app.loading.is_none() && hand.app.message.is_some() && hand.find("Drop a MIDI file here").is_none());
    hand.seconds(0.2);
    hand.until(|app| playing(app) == "2.mid");
    assert!(hand.app.message.is_none());
}

#[test]
fn a_song_deleted_since_is_passed_over() {
    let songs = Songs::new("deleted", &["1.mid", "2.mid", "3.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid", "3.mid"]);
    std::fs::remove_file(songs.0.join("2.mid")).unwrap();
    end(&mut hand);
    hand.until(|app| app.message.is_some());
    hand.seconds(3.1);
    hand.until(|app| playing(app) == "3.mid");
}

#[test]
fn a_new_drop_ends_the_wait() {
    let songs = Songs::new("new_drop", &["2.mid", "9.mid"]);
    std::fs::write(songs.0.join("1.mid"), b"nonsense").unwrap();
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    songs.drop_on(&mut hand, &["1.mid", "2.mid"]);
    hand.until(|app| app.message.is_some());
    hand.seconds(1.0);
    songs.drop_on(&mut hand, &["9.mid"]);
    hand.until(|app| playing(app) == "9.mid");
    hand.seconds(5.0);
    assert!(playing(&hand.app) == "9.mid" && hand.app.loading.is_none() && hand.app.queue.songs().len() == 1);
}

#[test]
fn a_new_drop_ends_a_search() {
    let songs = Songs::new("end_search", &["9.mid"]);
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    let (tx, rx) = crossbeam_channel::bounded(1);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    hand.app.looking.push(crate::Looking { rx, stop: stop.clone(), add: false });
    hand.rest();
    assert!(hand.find("Looking for songs…").is_some() && hand.find("Drop a MIDI file here").is_none());
    songs.drop_on(&mut hand, &["9.mid"]);
    assert!(stop.load(std::sync::atomic::Ordering::Relaxed) && tx.send(vec![]).is_err());
    hand.until(|app| playing(app) == "9.mid");
}

#[test]
fn a_click_on_a_broken_song_leaves_the_music() {
    let songs = Songs::new("leave_music", &["2.mid", "3.mid"]);
    std::fs::write(songs.0.join("1.mid"), b"nonsense").unwrap();
    let mut hand = songs.play(&["2.mid", "3.mid"]);
    let broken = hand.app.queue.add(vec![crate::queue::Song::new(songs.0.join("1.mid"), None)]).unwrap();
    hand.app.play_song(broken);
    hand.until(|app| app.message.is_some());
    hand.seconds(5.0);
    assert!(playing(&hand.app) == "2.mid" && hand.app.loading.is_none() && hand.app.skip_at.is_none() && hand.app.message.is_some());
}

#[test]
fn a_folder_is_searched_and_played() {
    let songs = Songs::new("folder", &["1.mid", "2.mid", "3.mid"]);
    let mut hand = songs.play(&[""]);
    assert_eq!((playing(&hand.app), hand.app.queue.songs().len()), ("1.mid".into(), 3));
    let empty = songs.0.join("empty");
    std::fs::create_dir(&empty).unwrap();
    hand.drop_files(&[&empty]);
    hand.until(|app| app.message.is_some());
    assert_eq!(hand.app.message.as_ref().unwrap().text, "No MIDI files in that folder.");
    assert_eq!((playing(&hand.app), hand.app.queue.songs().len()), ("1.mid".into(), 3));
}

#[test]
fn control_and_arrows_change_the_song() {
    let songs = Songs::new("control_arrows", &["1.mid", "2.mid", "3.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid", "3.mid"]);
    hand.press(Key::ArrowRight, Modifiers::COMMAND);
    hand.until(|app| playing(app) == "2.mid");
    hand.press(Key::ArrowLeft, Modifiers::COMMAND);
    hand.until(|app| playing(app) == "1.mid");
    hand.app.seek(4_000_000);
    while hand.sent.try_recv().is_ok() {}
    hand.press(Key::ArrowLeft, Modifiers::COMMAND);
    assert!(hand.sent.try_iter().any(|c| matches!(c, PlayerCommand::Seek(0))) && hand.app.loading.is_none());
}

/// Next while the next one still loads goes one further, and Previous then stays with what plays.
#[test]
fn next_goes_on_from_what_loads() {
    let songs = Songs::new("next_twice", &["1.mid", "2.mid", "3.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid", "3.mid"]);
    let id: Vec<u64> = hand.app.queue.songs().iter().map(|s| s.id).collect();
    hand.app.next_song();
    hand.app.next_song();
    assert_eq!(hand.app.loading_id, Some(id[2]));
    hand.app.previous_song(9_000_000);
    assert_eq!(hand.app.loading_id, Some(id[1]));
    hand.app.previous_song(9_000_000);
    assert!(hand.app.loading.is_none() && hand.app.loading_id.is_none() && playing(&hand.app) == "1.mid");
}

#[test]
fn unload_and_cancel_stop_the_queue() {
    let songs = Songs::new("unload_cancel", &["1.mid", "2.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid"]);
    hand.app.unload();
    hand.seconds(5.0);
    assert!(hand.app.loading.is_none() && hand.app.current_song.is_none() && hand.find("Drop a MIDI file here").is_some());
    let mut hand = songs.play(&["1.mid", "2.mid"]);
    end(&mut hand);
    hand.app.cancel_loading();
    hand.seconds(5.0);
    assert!(hand.app.loading.is_none() && hand.app.current_song.is_none());
    assert_eq!(hand.app.queue.next(), Some(hand.app.queue.songs()[1].id));
}

#[test]
fn a_dropped_archive_of_several_asks_unless_it_is_one_of_many() {
    use std::io::Write;
    let songs = Songs::new("several", &["1.mid"]);
    let mut zip = zip::ZipWriter::new(std::fs::File::create(songs.0.join("2.zip")).unwrap());
    for name in ["a.mid", "b.mid"] {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(&std::fs::read(songs.0.join("1.mid")).unwrap()).unwrap();
    }
    zip.finish().unwrap();
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    songs.drop_on(&mut hand, &["2.zip"]);
    hand.rest();
    hand.click_on("b.mid");
    hand.until(|app| app.current_song.is_some());
    assert_eq!(hand.app.queue.songs()[0].name(), "2.zip › b.mid");
    songs.drop_on(&mut hand, &["2.zip", "1.mid"]);
    assert!(hand.app.choosing.is_none() && hand.app.queue.songs().len() == 2);
}

#[test]
fn every_dialog_opens_and_closes_with_escape() {
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    // (and shows its last line, also after one with less in it)
    for (what, title, last) in [("downloading", "Update", "Cancel"), ("update", "Update", "Later"), ("failed", "Update", "Later"),
        ("export", "Export video", "Start export"), ("archive", "Open from songs.zip", "300 MIDI files in this archive. Pick one:"),
        ("diagnose", "Diagnose · nothing.mid", ""), ("benchmark", "Benchmark", "Hands off the mouse. Every program left open costs points."),
        ("score", "Benchmark", "Copy to share")]
    {
        hand.show(what, "nothing.mid");
        let top = hand.find(title).unwrap_or_else(|| panic!("{what} doesn't show"));
        assert!(last.is_empty() || hand.find_below(last, top.y + 20.0).is_some(), "{what} is cut off or over its title");
        hand.press(Key::Escape, Modifiers::NONE);
        assert!(hand.find(title).is_none(), "{what} stays");
    }
}

#[test]
fn closing_diagnose_stops_the_reading() {
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    hand.show("diagnose", "nothing.mid");
    let progress = hand.app.diagnose.as_ref().unwrap().progress.clone();
    assert!(!progress.add(0).is_err());
    hand.press(Key::Escape, Modifiers::NONE);
    assert!(progress.add(0).is_err());
}

#[test]
fn a_song_is_picked_from_an_archive() {
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    hand.app.choosing = Some(("songs.zip".into(), vec![("one.mid".into(), 700), ("two.mid".into(), 7000)]));
    hand.rest();
    hand.click_on("two.mid");
    assert!(hand.app.choosing.is_none());
    let name = hand.app.loading.as_ref().map(|l| l.name.clone()).or(hand.app.message.as_ref().map(|m| m.text.clone())).unwrap();
    assert!(name.contains("two.mid") || name.contains("songs.zip"), "{name}");
}

#[test]
fn escape_leaves_a_dialogs_field_before_the_dialog() {
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    hand.show("export", "");
    hand.click_on("song.mp4");
    hand.type_text("a");
    hand.press(Key::Escape, Modifiers::NONE);
    assert!(hand.app.export.open);
    hand.press(Key::Escape, Modifiers::NONE);
    assert!(!hand.app.export.open);
}

#[test]
fn escape_stops_no_export() {
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    hand.show("export", "");
    let cancelled = hand.app.export.pretend_running();
    hand.press(Key::Escape, Modifiers::NONE);
    assert!(hand.app.export.open && !cancelled.load(std::sync::atomic::Ordering::Relaxed));
    hand.click_on("Cancel");
    assert!(cancelled.load(std::sync::atomic::Ordering::Relaxed));
}

/// Where the settings lie over the notes, what went wrong still shows whole and can be dismissed.
#[test]
fn the_settings_hide_no_notice() {
    for size in [(853.0, 480.0), (560.0, 360.0), (1280.0, 760.0)] {
        let mut hand = Hand::new(Settings::default(), size, 1.0);
        hand.press(Key::Comma, Modifiers::COMMAND);
        hand.app.message = Some(crate::chrome::Message { text: "Couldn't open a file with quite a long name.mid: MIDI Parse Error".into(), damaged: false });
        hand.rest();
        hand.click_on("Dismiss");
        assert!(hand.app.message.is_none(), "{size:?}");
    }
}

/// Closing the settings while a number is being typed drops it.
#[test]
fn a_number_left_half_typed_is_gone() {
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    hand.press(Key::Comma, Modifiers::COMMAND);
    hand.click_on("Speed");
    hand.click_on("Unlimited");
    hand.type_text("144");
    for _ in 0..2 { hand.press(Key::Comma, Modifiers::COMMAND); }
    assert!(hand.app.panel == crate::chrome::Panel::Settings && hand.find("Unlimited").is_some());
}

fn endless_load() -> crate::Loading {
    crate::Loading { name: "song.mid".into(), path: "song.mid".into(), rx: crossbeam_channel::never(), progress: Default::default(), total: 1, started: std::time::Instant::now() }
}

/// Puts a load in the place of the real one: it ends when the sender says so.
fn load_by_hand(hand: &mut Hand) -> crossbeam_channel::Sender<Result<Arc<crate::song::SongData>, String>> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    hand.app.loading = Some(crate::Loading { rx, ..endless_load() });
    tx
}

#[test]
fn a_song_that_ends_while_a_broken_one_loads_goes_on() {
    let songs = Songs::new("ends_while_loading", &["1.mid", "2.mid", "3.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid", "3.mid"]);
    hand.app.next_song();
    let load = load_by_hand(&mut hand);
    end(&mut hand);
    assert!(playing(&hand.app) == "1.mid" && hand.app.loading.is_some());
    load.send(Err("broken".into())).unwrap();
    hand.run(vec![]);
    assert!(hand.app.message.is_some() && hand.app.queue.songs()[1].broken);
    hand.seconds(2.9);
    assert!(hand.app.loading.is_none());
    for _ in 0..20 { if hand.app.loading.is_none() { hand.run(vec![]); } }
    assert!(hand.app.loading.is_some() && hand.app.current_song.is_none(), "never two in memory");
    hand.until(|app| playing(app) == "3.mid");
}

/// The end is forgotten when the song is played again from somewhere.
#[test]
fn a_song_sought_back_after_its_end_plays_on() {
    let songs = Songs::new("sought_back", &["1.mid", "2.mid", "3.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid", "3.mid"]);
    hand.app.next_song();
    let load = load_by_hand(&mut hand);
    end(&mut hand);
    hand.app.seek(0);
    hand.app.toggle_play(0);
    load.send(Err("broken".into())).unwrap();
    hand.seconds(5.0);
    assert!(playing(&hand.app) == "1.mid" && hand.app.loading.is_none());
}

/// An FL project's opening waits at its end for the rest; without a rest it plays on.
#[test]
fn an_opening_whose_rest_never_comes_plays_on() {
    let songs = Songs::new("opening", &["1.mid", "2.mid"]);
    for cancel in [true, false] {
        let mut hand = songs.play(&["1.mid", "2.mid"]);
        let load = load_by_hand(&mut hand);
        hand.app.loading_id = Some(hand.app.queue.songs()[0].id);
        hand.app.quick = Some((0, false));
        hand.run(vec![]);
        assert!(!hand.app.last_telemetry.is_playing && hand.app.quick == Some((0, true)), "it waits");
        if cancel { hand.press(Key::Escape, Modifiers::NONE); } else { load.send(Err("broken".into())).unwrap(); }
        hand.seconds(0.1);
        assert!(hand.app.last_telemetry.is_playing && hand.app.quick.is_none() && hand.app.loading.is_none(), "cancel: {cancel}");
        end(&mut hand);
        hand.until(|app| playing(app) == "2.mid");
    }
}

/// Next and then Previous during an opening: its rest is loaded after all.
#[test]
fn going_back_to_an_opening_loads_its_rest() {
    let songs = Songs::new("back_to_opening", &["1.mid", "2.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid"]);
    let id = hand.app.queue.songs()[0].id;
    let first = crate::queue::Song { facts: None, ..hand.app.queue.songs()[0].clone() };
    let second = hand.app.queue.songs()[1].clone();
    hand.app.queue.replace(vec![first, second]); // (as while only its opening is known)
    let ids: Vec<u64> = hand.app.queue.songs().iter().map(|s| s.id).collect();
    assert_ne!(ids[0], id);
    hand.app.queue.started(ids[0]);
    hand.app.next_song();
    hand.app.previous_song(0);
    assert_eq!(hand.app.loading_id, Some(ids[0]));
}

#[test]
fn songs_added_during_a_search_come_after_it() {
    let songs = Songs::new("added_during", &["1.mid", "9.mid"]);
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    let (tx, rx) = crossbeam_channel::bounded(1);
    hand.app.looking.push(crate::Looking { rx, stop: Default::default(), add: false });
    hand.press(Key::L, Modifiers::COMMAND);
    songs.drop_on(&mut hand, &["9.mid"]);
    for _ in 0..20 { hand.run(vec![]); std::thread::sleep(Duration::from_millis(5)); }
    assert!(hand.app.current_song.is_none() && hand.app.loading.is_none() && hand.app.queue.songs().is_empty(), "it waits for the folder");
    tx.send(vec![crate::queue::Song::new(songs.0.join("1.mid"), None)]).unwrap();
    hand.until(|app| playing(app) == "1.mid" && app.looking.is_empty());
    hand.seconds(1.0);
    let names: Vec<_> = hand.app.queue.songs().iter().map(|s| s.name()).collect();
    assert!(names == ["1.mid", "9.mid"] && playing(&hand.app) == "1.mid" && hand.app.loading.is_none(), "{names:?}");
}

/// The screen would go dark while nobody touches the mouse.
#[test]
fn the_screen_stays_on_while_a_watched_song_plays() {
    let songs = Songs::new("screen_on", &["1.mid", "2.mid"]);
    let mut hand = songs.play(&["1.mid", "2.mid"]);
    hand.run(vec![]);
    assert!(!hand.app.watch.keeps_screen);
    hand.press(Key::F11, Modifiers::NONE);
    assert!(hand.app.watch.keeps_screen);
    end(&mut hand);
    assert!(hand.app.loading.is_some() && hand.app.watch.keeps_screen, "and between two songs");
    hand.until(|app| app.current_song.is_some());
    hand.press(Key::Space, Modifiers::NONE);
    assert!(!hand.app.watch.keeps_screen, "not while paused");
    hand.press(Key::Space, Modifiers::NONE);
    assert!(hand.app.watch.keeps_screen);
    hand.press(Key::F11, Modifiers::NONE);
    assert!(!hand.app.watch.keeps_screen);
}

/// Whether the top bar shows.
fn bars(hand: &Hand) -> bool { hand.find("Tempo").is_some() }

/// Watching these songs, with the bars gone.
fn watching(songs: &Songs, names: &[&str]) -> Hand {
    let mut hand = songs.play(names);
    hand.press(Key::F11, Modifiers::NONE);
    hand.seconds(2.1);
    assert!(hand.app.watch.on && !bars(&hand));
    hand
}

#[test]
fn watching_hides_the_bars_and_keeps_the_notes() {
    let songs = Songs::new("watching", &["1.mid"]);
    let mut hand = songs.play(&["1.mid"]);
    let before = hand.app.notes;
    hand.press(Key::F11, Modifiers::NONE);
    assert!(hand.commands.contains(&egui::ViewportCommand::Fullscreen(true)));
    let all = hand.app.notes;
    assert!(bars(&hand) && hand.cursor != egui::CursorIcon::None && all.height() > before.height() + 60.0 && all.width() == 1280.0);
    hand.seconds(2.1);
    assert!(!bars(&hand) && hand.cursor == egui::CursorIcon::None && hand.app.notes == all);
    while hand.sent.try_recv().is_ok() {}
    hand.press(Key::Space, Modifiers::NONE);
    hand.press(Key::ArrowRight, Modifiers::NONE);
    let sent: Vec<PlayerCommand> = hand.sent.try_iter().collect();
    assert!(matches!(sent[..], [PlayerCommand::Pause, PlayerCommand::Seek(5_000_000..)]) && !bars(&hand));
    hand.to(600.0, 300.0);
    hand.seconds(0.1);
    assert!(bars(&hand) && hand.cursor != egui::CursorIcon::None && hand.app.notes == all);
    hand.press(Key::L, Modifiers::COMMAND);
    assert!(hand.find("Queue").is_some() && hand.app.notes == all);
    hand.press(Key::F11, Modifiers::NONE);
    hand.press(Key::L, Modifiers::COMMAND);
    assert!(!hand.app.watch.on && hand.app.notes == before && hand.commands.contains(&egui::ViewportCommand::Fullscreen(false)));
}

#[test]
fn an_open_panel_or_menu_keeps_the_bars() {
    let songs = Songs::new("keeps_bars", &["1.mid"]);
    let mut hand = watching(&songs, &["1.mid"]);
    hand.press(Key::L, Modifiers::COMMAND);
    hand.seconds(5.0);
    assert!(bars(&hand));
    hand.press(Key::L, Modifiers::COMMAND);
    hand.seconds(0.1);
    assert!(!bars(&hand));
    let more = hand.more();
    hand.to(more.x, more.y + 200.0);
    hand.seconds(0.1);
    hand.click(more.x, more.y);
    hand.to(more.x + 10.0, more.y + 60.0);
    hand.seconds(5.0);
    assert!(bars(&hand) && hand.find("Leave fullscreen").is_some());
    hand.click(300.0, 300.0);
    hand.seconds(2.1);
    assert!(!bars(&hand));
    for y in [20.0, 750.0] {
        hand.to(420.0, y);
        hand.seconds(5.0);
        assert!(bars(&hand), "the mouse is on a bar");
        hand.to(420.0, 300.0);
        hand.seconds(2.1);
        assert!(!bars(&hand));
    }
}

#[test]
fn the_menu_and_the_window_button_leave() {
    let songs = Songs::new("menu_leaves", &["1.mid"]);
    let mut hand = songs.play(&["1.mid"]);
    let more = hand.more();
    hand.click(more.x, more.y);
    hand.click_on("Fullscreen");
    assert!(hand.app.watch.on);
    hand.click(more.x, more.y);
    hand.click_on("Leave fullscreen");
    assert!(!hand.app.watch.on);
    if !crate::chrome::OWN_TITLE_BAR { return; }
    hand.press(Key::F11, Modifiers::NONE);
    hand.commands.clear();
    hand.drag(pos2(550.0, 23.0), pos2(600.0, 90.0));
    assert!(hand.app.watch.on && hand.commands.is_empty(), "the bar moves no fullscreen window: {:?}", hand.commands);
    hand.click(1280.0 - 66.0, 23.0);
    assert!(!hand.app.watch.on && hand.commands == [egui::ViewportCommand::Fullscreen(false)]);
}

#[test]
fn escape_leaves_last() {
    let songs = Songs::new("escape_last", &["1.mid"]);
    let mut hand = watching(&songs, &["1.mid"]);
    hand.press(Key::Comma, Modifiers::COMMAND);
    hand.seconds(0.1);
    hand.click_on("Search settings");
    hand.show("update", "");
    hand.app.loading = Some(endless_load());
    hand.rest();
    let state = |hand: &Hand| (hand.app.loading.is_some(), hand.find("Update").is_some(), hand.ctx.wants_keyboard_input(), hand.app.watch.on);
    assert_eq!(state(&hand), (true, true, true, true));
    let mut seen = vec![];
    for _ in 0..4 {
        hand.press(Key::Escape, Modifiers::NONE);
        seen.push(hand.app.watch.on);
    }
    assert!(seen[0] && seen[1] && !seen[3], "{seen:?}");
    assert_eq!(state(&hand), (false, false, false, false));
}

#[test]
fn the_bars_stay_away_between_songs() {
    let songs = Songs::new("between", &["1.mid", "3.mid"]);
    std::fs::write(songs.0.join("2.mid"), b"nonsense").unwrap();
    for names in [&["1.mid", "3.mid"][..], &["1.mid", "2.mid", "3.mid"][..]] {
        let mut hand = watching(&songs, names);
        end(&mut hand);
        for _ in 0..3000 {
            assert!(!bars(&hand) && hand.cursor == egui::CursorIcon::None);
            if playing(&hand.app) == "3.mid" { break; }
            hand.run(vec![]);
            if hand.app.loading.is_some() { std::thread::sleep(Duration::from_millis(5)); }
        }
        assert_eq!(playing(&hand.app), "3.mid");
        for _ in 0..60 { hand.run(vec![]); assert!(!bars(&hand)); }
    }
}

#[test]
fn without_a_song_the_bars_stay() {
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    hand.press(Key::F11, Modifiers::NONE);
    hand.seconds(5.0);
    assert!(bars(&hand) && hand.find("Open MIDI").is_some());
}

/// The system can take a window out of fullscreen too.
#[test]
fn a_window_that_leaves_fullscreen_ends_it() {
    let songs = Songs::new("system_leaves", &["1.mid"]);
    let mut hand = watching(&songs, &["1.mid"]);
    hand.fullscreen = Some(false); // (not there yet)
    hand.seconds(0.1);
    hand.fullscreen = Some(true);
    hand.seconds(0.1);
    assert!(hand.app.watch.on);
    hand.fullscreen = Some(false);
    hand.seconds(0.1);
    assert!(!hand.app.watch.on && bars(&hand));
}

/// A problem shows below the top bar, and can be dismissed there.
#[test]
fn a_notice_is_not_under_the_bar() {
    let songs = Songs::new("notice_bar", &["1.mid"]);
    let mut hand = watching(&songs, &["1.mid"]);
    hand.app.message = Some(crate::chrome::Message { text: "Something is wrong".into(), damaged: false });
    hand.to(600.0, 400.0);
    hand.rest();
    assert!(bars(&hand) && hand.find("Dismiss").unwrap().y > 60.0);
    hand.click_on("Dismiss");
    assert!(hand.app.message.is_none());
}

#[test]
fn escape_cancels_a_load_before_it_closes_a_dialog() {
    let mut hand = Hand::new(Settings::default(), (1280.0, 760.0), 1.0);
    hand.show("update", "");
    hand.app.loading = Some(endless_load());
    hand.press(Key::Escape, Modifiers::NONE);
    assert!(hand.app.loading.is_none() && hand.find("Update").is_some());
}

/// A frame that was prepared but never submitted (a window minimised, or just resized) takes nothing with it.
#[test]
fn a_lost_frame_is_rendered_by_the_next() {
    if gpu::Offscreen::new(64, 64).is_err() { eprintln!("no GPU, skipped"); return; }
    let _alone = gpu::GPU_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let path = song_file(&std::env::temp_dir(), &format!("kimrashi-lost-frame-{}.mid", std::process::id()), 40);
    let picture = |lose: bool| {
        let shots = Shots::new(&std::env::temp_dir().to_string_lossy());
        let cfg = Settings { view: crate::settings::ViewMode::Perspective, note_speed: 5.0, ..Settings::default() };
        let mut hand = Hand::new(cfg, (640.0, 400.0), 1.0);
        hand.frame.wgpu_render_state = Some(shots.state.clone());
        hand.step(&format!("open:{}", path.display()), &shots);
        hand.rest();
        if lose { for _ in 0..2 { shots.lose(&mut hand); } }
        shots.pixels(&mut hand).2
    };
    let (whole, after) = (picture(false), picture(true));
    std::fs::remove_file(&path).unwrap();
    let different = whole.chunks(4).zip(after.chunks(4)).filter(|(a, b)| a != b).count();
    assert!(whole.chunks(4).filter(|p| p[0].max(p[1]).max(p[2]) > 120).count() > 1000, "there are notes");
    assert_eq!(different, 0, "pixels that differ");
}

/// Pictures of the interface, for looking at it: `KIM_SHOTS="click:Effects;shot:effects;size:853x640;shot:narrow"`, with
/// `KIM_SHOTS_DIR`, `KIM_SHOTS_SETTINGS` (a settings.json), `KIM_SHOTS_SIZE` (1280x760) and `KIM_SHOTS_SCALE`. `tools/ui-shot.sh` runs it.
#[test]
#[ignore = "makes pictures"]
fn ui_shots() {
    let var = |name: &str, or: &str| std::env::var(format!("KIM_SHOTS{name}")).unwrap_or(or.to_owned());
    let settings = var("_SETTINGS", "");
    let cfg = if settings.is_empty() { Settings::default() } else { Settings::from_json(&std::fs::read_to_string(settings).unwrap()) };
    let size = var("_SIZE", "1280x760");
    let (w, h) = size.split_once('x').unwrap();
    let shots = Shots::new(&var("_DIR", "target/shots"));
    let mut hand = Hand::new(cfg, (w.parse().unwrap(), h.parse().unwrap()), var("_SCALE", "1").parse().unwrap());
    hand.frame.wgpu_render_state = Some(shots.state.clone());
    hand.ctx.set_fonts(crate::cjk::definitions(true));
    for step in var("", "shot:main").split(';') { hand.step(step, &shots); }
}
