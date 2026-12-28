mod omnimidi;
mod output;
mod archive;
mod bench;
mod benchmark;
mod render;
mod render_bench;
mod queue;
mod queue_ui;
mod seek;
mod cjk;
mod export;
mod export_ui;
mod clock;
mod device;
mod diagnose;
mod gpu;
mod pfa;
mod parser;
mod player;
mod settings;
mod settings_ui;
#[cfg(test)]
mod shots;
mod song;
mod tempo;
mod theme;
mod ui;
mod parallax;
mod strip;
mod matrix;
mod confetti;
mod glow;
mod svms;
mod sig;
mod update;
mod vsync;
mod watch;
mod icons;
mod chrome;
mod stats;
mod widgets;

use clock::PlaybackClock;
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::{
    egui::{self, Color32, CornerRadius, Pos2, Rect, Sense, Stroke},
};
use omnimidi::OmniMIDI;
use player::{Player, PlayerCommand, PlayerTelemetry};
use rayon::prelude::*;
use parser::{ChordReader, Moment, Place};
use settings::{Settings};
use song::SongData;
use ui::{draw_piano_roll, format_timestamp, si, secs, key_columns, is_black_key};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use std::io::Write as _;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use winapi::um::timeapi::{timeBeginPeriod, timeEndPeriod};

#[cfg(target_os = "windows")]
struct TimerResolutionGuard;

#[cfg(target_os = "windows")]
impl TimerResolutionGuard {
    fn new() -> Option<Self> {
        unsafe {
            if timeBeginPeriod(1) == 0 {
                Some(Self)
            } else {
                None
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        unsafe {
            timeEndPeriod(1);
        }
    }
}

#[cfg(target_os = "windows")]
type TimerGuard = Option<TimerResolutionGuard>;

#[cfg(not(target_os = "windows"))]
type TimerGuard = Option<()>;

#[cfg(target_os = "windows")]
fn create_timer_guard() -> TimerGuard {
    TimerResolutionGuard::new()
}

#[cfg(not(target_os = "windows"))]
fn create_timer_guard() -> TimerGuard {
    None
}

/// Keys a note can be on: 256-key MIDIs use the whole byte (see `parser::data_byte`).
pub(crate) const KEYS: usize = 256;

const DEFAULT_PITCH_MIN: u8 = 21;
const DEFAULT_PITCH_MAX: u8 = 108;
/// Arrow-key seek step.
const SYNTH_LIMIT_OFF: f64 = 20_000_000.0;
/// Seconds that the problem with a song shows before the next one loads.
const SKIP_AFTER: f64 = 3.0;
/// Previous goes back to the start of a song that has played for longer.
const RESTART_US: u64 = 3_000_000;
const NOTE_HOLD_MICROS: u64 = 1_000; // keep notes visible 1ms after Note Off to avoid abrupt drop

/// Warnings and errors from wgpu, egui and the rest, to stderr: on an old GPU this is where its
/// driver says what it can't do.
struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, m: &log::Metadata) -> bool { m.level() <= log::Level::Warn }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) { eprintln!("{} {}: {}", r.level(), r.target(), r.args()); }
    }
    fn flush(&self) {}
}

fn main() {
    static LOG: StderrLog = StderrLog;
    if log::set_logger(&LOG).is_ok() { log::set_max_level(log::LevelFilter::Warn); }
    let _timer = create_timer_guard();
    if bench::run_from_args() || export::run_from_args() || render::run_from_args() || render_bench::run_from_args() || render_bench::run_seek_from_args() || strip::run_from_args() || benchmark::run_from_args() || update::run_from_args() {
        return;
    }
    update::cleanup_old();
    let omni_opt: Option<Arc<OmniMIDI>> = unsafe {
        match OmniMIDI::load::<&str>(None) {
            Ok(om) => Some(Arc::new(om)),
            Err(e) => {
                eprintln!("Failed to load {}: {}", omnimidi::KDMAPI_LIB, e);
                None
            }
        }
    };

    let kdmapi = omni_opt.as_ref().is_some_and(|o| unsafe { o.available() });
    if omni_opt.is_some() && !kdmapi {
        eprintln!("KDMAPI not available.");
    }
    let cfg = Settings::load();
    let outputs = output::list_outputs(kdmapi);
    let output_idx = outputs.iter().position(|(_, n)| *n == cfg.output).unwrap_or(0);
    let initial_output = outputs
        .get(output_idx)
        .map_or(output::OutputChoice::Kdmapi, |(choice, _)| choice.clone());

    let (cmd_tx, cmd_rx) = unbounded::<PlayerCommand>();
    let (telemetry_tx, telemetry_rx) = player::latest::<PlayerTelemetry>();
    let stop = Arc::new(AtomicBool::new(false));
    let clock = Arc::new(PlaybackClock::new());

    Player::new(
        omni_opt.clone(),
        initial_output,
        cmd_rx,
        telemetry_tx,
        stop.clone(),
        clock.clone(),
    );

    let _ = cmd_tx.send(PlayerCommand::SetSkipping(cfg.skip_notes));
    let _ = cmd_tx.send(PlayerCommand::SetCollapse(cfg.collapse_us()));
    let _ = cmd_tx.send(PlayerCommand::SetSvmsBatch(cfg.svms_batch));
    let _ = cmd_tx.send(PlayerCommand::SetSvmsDirect(cfg.svms_direct));
    let _ = cmd_tx.send(PlayerCommand::SetLongData(cfg.long_data));
    if cfg.synth_limit < SYNTH_LIMIT_OFF {
        let _ = cmd_tx.send(PlayerCommand::SetSynthLimit(cfg.synth_limit as u32));
    }

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Kimrashi")
            .with_icon(egui::IconData {
                rgba: include_bytes!("../assets/icon64.rgba").to_vec(),
                width: 64,
                height: 64,
            })
            .with_inner_size([1280.0, 720.0])
            .with_min_inner_size([560.0, 360.0])
            .with_decorations(!chrome::OWN_TITLE_BAR),
        depth_buffer: gpu::DEPTH_BITS,
        // Real swap-chain VSync (fixed at startup). Waiting for the blank by hand and then
        // presenting uncapped tears wherever the scanout happens to be when the frame lands.
        wgpu_options: egui_wgpu::WgpuConfiguration {
            present_mode: if cfg.vsync {
                eframe::wgpu::PresentMode::Fifo
            } else {
                eframe::wgpu::PresentMode::AutoNoVsync
            },
            // With VSync the CPU runs only one frame ahead of the display so Fifo really paces it.
            // Without it, two: the CPU builds the next frame while the GPU draws this one, instead of
            // taking turns (an HD 4000 laptop: ~20 ms CPU + ~16 ms GPU a dense frame, 30 fps either way).
            desired_maximum_frame_latency: Some(if cfg.vsync { 1 } else { 2 }),
            wgpu_setup: egui_wgpu::WgpuSetupCreateNew {
                instance_descriptor: eframe::wgpu::InstanceDescriptor {
                    backends: gpu::backends(cfg.graphics), ..eframe::wgpu::InstanceDescriptor::from_env_or_default()
                },
                // egui asks for wgpu's conservative default limits (256 MB buffers);
                // take the adapter's real buffer limit so dense songs fit.
                device_descriptor: Arc::new(|adapter| {
                    let mut desc = (egui_wgpu::WgpuSetupCreateNew::default().device_descriptor)(adapter);
                    desc.memory_hints = gpu::MEMORY;
                    desc.required_limits.max_buffer_size = adapter.limits().max_buffer_size;
                    desc.required_limits.max_storage_buffer_binding_size = adapter.limits().max_storage_buffer_binding_size;
                    // Some OpenGL drivers (an HD 4000's) return nothing from texture samplers, so egui
                    // drew no text: on OpenGL egui reads its textures by texel fetch instead (see the
                    // patched vendor/egui-wgpu). KIM_TEXEL_FETCH=1 forces it on other backends.
                    let gl = adapter.get_info().backend == eframe::wgpu::Backend::Gl;
                    if gl || std::env::var("KIM_TEXEL_FETCH").is_ok_and(|v| v == "1") {
                        egui_wgpu::TEXEL_FETCH.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    // The same driver sometimes drew egui's text with half-updated buffers (stray
                    // triangles behind the stats): on OpenGL egui gets new buffers every frame.
                    egui_wgpu::FRESH_BUFFERS.store(gl, std::sync::atomic::Ordering::Relaxed);
                    desc
                }),
                // `KIM_ADAPTER=<part of a name>` picks that adapter, e.g. "Basic Render" for WARP (the
                // CPU renderer): a stand-in for weak GPUs.
                native_adapter_selector: std::env::var("KIM_ADAPTER").ok().map(|name| {
                    Arc::new(move |adapters: &[eframe::wgpu::Adapter], _: Option<&eframe::wgpu::Surface<'_>>| {
                        adapters.iter().find(|a| a.get_info().name.contains(&name)).cloned().ok_or_else(|| format!(
                            "KIM_ADAPTER={name}: none of {:?}", adapters.iter().map(|a| a.get_info().name).collect::<Vec<_>>()))
                    }) as egui_wgpu::NativeAdapterSelectorMethod
                }),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        ..Default::default()
    };

    // `kimrashi [files and folders] [--from m:ss]`: open them at startup, optionally seeking into the first song.
    let mut open = Vec::new();
    let mut open_at_us = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--from" => open_at_us = args.next().and_then(|t| bench::parse_time(&t).ok()),
            _ if !arg.starts_with("--") => open.push(std::path::PathBuf::from(arg)),
            _ => {}
        }
    }

    let ran = eframe::run_native(
        "kimrashi",
        native_options,
        Box::new(move |cc| {
            cjk::install(&cc.egui_ctx);
            cfg.ui_theme.apply(&cc.egui_ctx);
            draw_threads();
            if let Some(rs) = &cc.wgpu_render_state {
                let (info, limits) = (rs.adapter.get_info(), rs.device.limits());
                eprintln!("GPU: {} ({:?}, driver {} {}), max texture {} px", info.name, info.backend,
                    info.driver, info.driver_info, limits.max_texture_dimension_2d);
            }
            let mut state = AppState::new(cfg, outputs, output_idx, telemetry_rx, cmd_tx, stop, clock);
            state.open_at_us = open_at_us;
            state.updater.start_if_due();
            if !open.is_empty() { state.open_paths(open, false); }
            Ok(Box::new(state))
        }),
    );
    if let Err(e) = ran { eprintln!("Couldn't open the window: {e}"); }
}

/// Where a frame's CPU time went (see `FrameLog`).
#[derive(Default, Clone, Copy)]
struct FrameTimes {
    /// Decoding notes into the window, culling and sorting them.
    advance: AdvanceTimes,
    /// Turning the window into GPU instances.
    build: Duration,
    instances: usize,
    /// Notes decoded this frame.
    decoded: usize,
    /// Time between the previous `update` returning and this one starting: tessellation,
    /// the notes callback, submit, present and any wait on the swap chain or GPU.
    outside: Duration,
    /// Inside that: CPU time of the notes callback's `prepare` (upload) and `paint` (draw call).
    prepare: Duration,
    paint: Duration,
    /// Inside `prepare`: what the upload did (see `gpu::UploadStats`).
    upload: gpu::UploadStats,
    /// Inside `build`: keyboard, rows, bitset, packing, retire, cap (`VisibleNotes::build_profile`).
    profile: [Duration; 6],
    /// Rows of the row step answered from the cache / queried again (`VisibleNotes::row_counts`).
    rows: [usize; 2],
    /// Since the previous frame started, and the part of it spent in the frame limiter.
    interval: Duration,
    limiter: Duration,
    /// SVMS's audio blocks over their time lately, and its highest load (`svms::Stats`).
    svms: (u32, f32),
    /// See `strip::Strips::ahead_ms`.
    strip_ahead_ms: f32,
}

/// CPU time the calling thread has used, in cycles (0 where unknown).
fn thread_cycles() -> u64 {
    #[cfg(windows)]
    unsafe {
        extern "system" { fn QueryThreadCycleTime(thread: *mut std::ffi::c_void, cycles: *mut u64) -> i32; }
        let mut c = 0;
        QueryThreadCycleTime(winapi::um::processthreadsapi::GetCurrentThread() as _, &mut c);
        c
    }
    #[cfg(not(windows))]
    0
}

/// With `KIM_FRAMELOG=path` set, one line per second of average frame numbers.
struct FrameLog {
    file: std::fs::File,
    since: Instant,
    frames: u32,
    update: Duration,
    worst: Duration,
    /// Retain, decode, sort, cull, build.
    parts: [Duration; 5],
    /// Outside `update`, callback prepare, callback paint (see `FrameTimes`).
    outside: [Duration; 3],
    upload: gpu::UploadStats,
    profile: [Duration; 6],
    rows: [usize; 2],
    instances: usize,
    decoded: usize,
    intervals: Vec<f32>,
    cycles: u64,
    svms: (u32, f32),
    strip_ahead_ms: f32,
}

impl FrameLog {
    fn from_env() -> Option<Self> {
        let mut file = std::fs::File::create(std::env::var_os("KIM_FRAMELOG")?).ok()?;
        let _ = writeln!(
            file,
            "fps,update_ms,worst_update_ms,retain_ms,decode_ms,sort_ms,cull_ms,build_ms,instances,new_per_frame,outside_ms,prepare_ms,paint_ms,up_slots_ms,up_order_ms,up_writes,up_kb,bp_keyboard,bp_rows,bp_bitset,bp_packing,bp_retire,bp_cap,rows_reused,rows_queried,frame_p50,frame_p99,frame_max,over_25ms,svms_over_budget,svms_load_max,strip_ahead_min_ms"
        );
        Some(Self::new(file))
    }

    fn new(file: std::fs::File) -> Self {
        Self {
            file,
            since: Instant::now(),
            frames: 0,
            update: Duration::ZERO,
            worst: Duration::ZERO,
            parts: [Duration::ZERO; 5],
            outside: [Duration::ZERO; 3],
            upload: Default::default(),
            profile: [Duration::ZERO; 6],
            rows: [0; 2],
            instances: 0,
            decoded: 0,
            intervals: Vec::new(),
            cycles: thread_cycles(),
            svms: (0, 0.0),
            strip_ahead_ms: f32::MAX,
        }
    }

    fn record(&mut self, update: Duration, t: &FrameTimes) {
        self.frames += 1;
        self.update += update;
        self.worst = self.worst.max(update);
        let a = t.advance;
        self.svms = t.svms;
        self.strip_ahead_ms = self.strip_ahead_ms.min(t.strip_ahead_ms);
        self.intervals.push(t.interval.as_secs_f32() * 1e3);
        let cycles = thread_cycles();
        if t.interval >= Duration::from_millis(25) {
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            let _ = writeln!(self.file, "late,{:.1},limiter {:.1},outside {:.1} (prepare {:.1}),update {:.1} (retain {:.1} decode {:.1} cull {:.1} build {:.1}: rows {:.1} pack {:.1}),Mcycles {:.1},new {}",
                ms(t.interval), ms(t.limiter), ms(t.outside), ms(t.prepare), ms(update), ms(a.retain), ms(a.decode), ms(a.cull), ms(t.build), ms(t.profile[1]), ms(t.profile[3]),
                (cycles - self.cycles) as f64 / 1e6, t.decoded);
        }
        self.cycles = cycles;
        if update >= Duration::from_millis(30) {
            // A hitch: the second's averages hide it, so say where this frame went.
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            let _ = writeln!(
                self.file,
                "spike,{:.1},retain {:.1},decode {:.1},sort {:.1},cull {:.1},build {:.1},instances {},decoded {}",
                ms(update), ms(a.retain), ms(a.decode), ms(a.sort), ms(a.cull), ms(t.build), t.instances, t.decoded
            );
        }
        for (sum, d) in self.parts.iter_mut().zip([a.retain, a.decode, a.sort, a.cull, t.build]) {
            *sum += d;
        }
        for (sum, d) in self.outside.iter_mut().zip([t.outside, t.prepare, t.paint]) {
            *sum += d;
        }
        for (sum, d) in self.profile.iter_mut().zip(t.profile) {
            *sum += d;
        }
        for (sum, c) in self.rows.iter_mut().zip(t.rows) { *sum += c; }
        let u = &mut self.upload;
        (u.slots, u.order, u.writes, u.bytes) = (u.slots + t.upload.slots, u.order + t.upload.order, u.writes + t.upload.writes, u.bytes + t.upload.bytes);
        self.instances = self.instances.max(t.instances);
        self.decoded += t.decoded;
        if self.since.elapsed() >= Duration::from_secs(1) { self.flush(); }
    }

    fn flush(&mut self) {
        if self.frames > 0 {
            let wall = self.since.elapsed();
            let n = self.frames.max(1) as f64;
            let ms = |d: Duration| d.as_secs_f64() * 1e3;
            self.intervals.sort_by(f32::total_cmp);
            let at = |q: f32| self.intervals[((self.intervals.len() - 1) as f32 * q) as usize];
            let _ = writeln!(
                self.file,
                "{:.1},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{},{},{:.2},{:.2},{:.2},{:.2},{:.2},{},{},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{},{},{:.1},{:.1},{:.1},{},{},{:.0},{:.0}",
                self.frames as f64 / wall.as_secs_f64(),
                ms(self.update) / n,
                ms(self.worst),
                ms(self.parts[0]) / n,
                ms(self.parts[1]) / n,
                ms(self.parts[2]) / n,
                ms(self.parts[3]) / n,
                ms(self.parts[4]) / n,
                self.instances,
                (self.decoded as f64 / n) as u64,
                ms(self.outside[0]) / n,
                ms(self.outside[1]) / n,
                ms(self.outside[2]) / n,
                ms(self.upload.slots) / n,
                ms(self.upload.order) / n,
                (self.upload.writes as f64 / n) as u64,
                (self.upload.bytes as f64 / n / 1024.0) as u64,
                ms(self.profile[0]) / n,
                ms(self.profile[1]) / n,
                ms(self.profile[2]) / n,
                ms(self.profile[3]) / n,
                ms(self.profile[4]) / n,
                ms(self.profile[5]) / n,
                (self.rows[0] as f64 / n) as u64,
                (self.rows[1] as f64 / n) as u64,
                at(0.5), at(0.99), at(1.0), self.intervals.iter().filter(|&&i| i >= 25.0).count(),
                self.svms.0, self.svms.1, self.strip_ahead_ms
            );
            let _ = self.file.flush();
            if let Ok(file) = self.file.try_clone() {
                *self = Self::new(file);
            }
        }
    }
}

#[derive(Clone)]
struct VisualSong {
    data: Arc<SongData>,
    /// One color per (track, channel) pair: index = channel rank + track * channels used. A new
    /// palette is a new `Arc` (see `strip`).
    colors: Arc<Vec<Color32>>,
    /// Each channel's place among the channels the file uses.
    channel_rank: [u8; 16],
    channels: usize,
    palette: theme::NotePalette,
    pitch_min: u8,
    pitch_max: u8,
}

impl VisualSong {
    fn new(data: Arc<SongData>) -> Self {
        let (pitch_min, pitch_max) = match data.midi.pitch_range {
            Some((lo, hi)) => (lo.min(DEFAULT_PITCH_MIN), hi.max(DEFAULT_PITCH_MAX)),
            None => (DEFAULT_PITCH_MIN, DEFAULT_PITCH_MAX),
        };
        let used = data.midi.channels_used;
        let channel_rank = std::array::from_fn(|c| (used & ((1u16 << c) - 1)).count_ones() as u8);
        let channels = used.count_ones().max(1) as usize;
        let mut song = Self { data, colors: Arc::default(), channel_rank, channels, palette: theme::NotePalette::default(), pitch_min, pitch_max };
        song.set_palette(theme::NotePalette::default(), &theme::default_custom(), 7);
        song
    }

    fn set_palette(&mut self, palette: theme::NotePalette, custom: &[[u8; 3]], rainbow: usize) {
        // ponytail: capped; past 65k pairs the colors just repeat.
        let pairs = (self.data.midi.source_tracks.max(1) * self.channels).min(65_536);
        self.colors = Arc::new(palette.colors(pairs, custom, rainbow));
        self.palette = palette;
    }

    /// Every track and every channel its own color, whichever the file has more of.
    fn color_for(&self, note: &NoteSegment) -> Color32 {
        if self.palette == theme::NotePalette::Pitch {
            return theme::pitch_color(note.pitch, self.pitch_min, self.pitch_max);
        }
        let i = self.channel_rank[note.channel() as usize % 16] as usize + note.track as usize * self.channels;
        self.colors[i % self.colors.len()]
    }
}

/// A note decoded for drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NoteSegment {
    start_us: u64,
    end_us: u64,
    source: u32,
    track: u16,
    channel: u8,
    pitch: u8,
}

/// Border suppression, kept in the spare high bits of `channel` (a segment is a piece of
/// a note when a newer note cut it or a newer note's end exposed it again).
const NO_START_BORDER: u8 = 0x10;
const NO_END_BORDER: u8 = 0x20;

impl NoteSegment {
    fn channel(&self) -> u8 { self.channel & 15 }
    /// Decode only removes notes completely covered by a later note. Pixel culling
    /// happens when drawing, without extending spans across track/colour boundaries.
    fn absorb(&self, prev: &mut NoteSegment) -> bool {
        let covers = self.start_us <= prev.start_us && self.end_us >= prev.end_us;
        if covers {
            *prev = NoteSegment { start_us: prev.start_us.min(self.start_us), end_us: prev.end_us.max(self.end_us), ..*self };
        }
        covers
    }
}

/// Push `note`, or merge it into the last note pushed on its key (see `absorb`).
/// `last` holds, per key, the index in `out` of the last note pushed there; only
/// those from `base` on count (earlier ones belong to other tracks).
fn push_culled(out: &mut Vec<NoteSegment>, last: &mut [usize; crate::KEYS], base: usize, note: NoteSegment) {
    let k = note.pitch as usize;
    let prev = if last[k] >= base { out.get_mut(last[k]) } else { None };
    if !prev.is_some_and(|prev| note.absorb(prev)) {
        last[k] = out.len();
        out.push(note);
    }
}

/// What one worker decoded, over a run of tracks.
struct Decoded {
    notes: Vec<NoteSegment>,
    last: [usize; crate::KEYS],
    /// Records looked at.
    scanned: usize,
    updates: Vec<NoteSegment>,
}

impl Decoded {
    fn new(notes: Vec<NoteSegment>) -> Self {
        Self { notes, last: [usize::MAX; crate::KEYS], scanned: 0, updates: Vec::new() }
    }
}

const NOTE_PAGE: usize = 2_048;

#[derive(Debug)]
struct NotePage {
    notes: Vec<NoteSegment>,
    first: usize,
    expiry: u64,
    pitches: [u64; 4],
}

#[derive(Default, Debug)]
struct NoteWindow {
    pages: Vec<Option<NotePage>>,
    /// Every page before this one has expired: per-frame work starts here, not at ID 0.
    first_live: usize,
    len: usize,
    live: usize,
    /// (expiry, page) entries; a page's real expiry may have grown since, so it is rechecked.
    due: std::collections::BinaryHeap<std::cmp::Reverse<(u64, usize)>>,
    /// Index ranges of expired pages (the note data is dropped on expiry).
    retired: std::collections::VecDeque<(usize, usize)>,
}

impl NoteWindow {
    fn len(&self) -> usize { self.len }
    fn get(&self, i: usize) -> Option<&NoteSegment> {
        let page = self.pages.get(i / NOTE_PAGE)?.as_ref()?;
        let offset = i % NOTE_PAGE;
        (offset >= page.first).then(|| page.notes.get(offset)).flatten()
    }
    fn entries_range(&self, first: usize, end: usize) -> impl DoubleEndedIterator<Item = (usize, &NoteSegment)> {
        let stop = end.div_ceil(NOTE_PAGE);
        let base = (first / NOTE_PAGE).max(self.first_live).min(stop);
        self.pages[base..stop].iter().enumerate()
            .filter_map(move |(p, page)| page.as_ref().map(|page| ((base + p) * NOTE_PAGE, page)))
            .flat_map(move |(base, page)| {
                let lo = first.saturating_sub(base).max(page.first).min(page.notes.len());
                let hi = end.saturating_sub(base).min(page.notes.len()).max(lo);
                page.notes[lo..hi].iter().enumerate().map(move |(i, note)| (base + lo + i, note))
            })
    }
    fn entries(&self) -> impl DoubleEndedIterator<Item = (usize, &NoteSegment)> { self.entries_range(0, self.len) }
    fn iter(&self) -> impl DoubleEndedIterator<Item = &NoteSegment> { self.entries().map(|(_, note)| note) }
    fn extend(&mut self, notes: Vec<NoteSegment>) {
        let mut notes = notes.into_iter();
        while notes.len() > 0 {
            let p = self.len / NOTE_PAGE;
            let offset = self.len % NOTE_PAGE;
            if p == self.pages.len() { self.pages.push(None); }
            self.first_live = self.first_live.min(p);
            let page = self.pages[p].get_or_insert_with(|| NotePage {
                notes: vec![NoteSegment { source: 0, start_us: 0, end_us: 0, track: 0, channel: 0, pitch: 0 }; offset],
                first: offset, expiry: 0, pitches: [0; 4],
            });
            let count = notes.len().min(NOTE_PAGE - offset);
            page.notes.reserve(count);
            for note in notes.by_ref().take(count) {
                page.expiry = page.expiry.max(note.end_us + NOTE_HOLD_MICROS);
                page.pitches[note.pitch as usize / 64] |= 1 << (note.pitch % 64);
                page.notes.push(note);
            }
            self.due.push(std::cmp::Reverse((page.expiry, p)));
            self.len += count;
            self.live += count;
        }
    }
    fn replace(&mut self, i: usize, note: NoteSegment) {
        let page = self.pages[i / NOTE_PAGE].as_mut().unwrap();
        page.notes[i % NOTE_PAGE] = note;
        // No heap entry needed: the one pushed by `extend` is never later than this, and a
        // due entry re-checks the page's real expiry.
        page.expiry = page.expiry.max(note.end_us + NOTE_HOLD_MICROS);
    }
    /// Releases due pages. Returns the pitches they held and their notes' total length (see `total_len_us`).
    fn expire(&mut self, now: u64) -> ([u64; 4], u64) {
        let mut pitches = [0; 4];
        let mut len_us = 0u64;
        // Only pages that are due are visited; scanning every page grew with the song.
        // A page is ~50 KB to free; a sustained note ending can expire tens of thousands at
        // once, so release a bounded number per frame (dead notes lingering a few frames
        // are harmless: row queries use times, not page liveness).
        let mut budget = 256;
        while let Some(&std::cmp::Reverse((due, p))) = self.due.peek() {
            if due > now || budget == 0 { break; }
            self.due.pop();
            let Some(page) = self.pages[p].as_ref() else { continue };
            if page.expiry > now { self.due.push(std::cmp::Reverse((page.expiry, p))); continue; }
            budget -= 1;
            let page = self.pages[p].take().unwrap();
            self.live -= page.notes.len() - page.first;
            len_us = page.notes[page.first..].iter().fold(len_us, |a, n| a.saturating_add(n.end_us.saturating_sub(n.start_us)));
            for k in 0..4 { pitches[k] |= page.pitches[k]; }
            self.retired.push_back((p * NOTE_PAGE + page.first, p * NOTE_PAGE + page.notes.len()));
        }
        while self.pages.get(self.first_live).is_some_and(|page| page.is_none()) { self.first_live += 1; }
        (pitches, len_us)
    }
    /// First note ID that can still be live (a multiple of 64).
    fn live_base(&self) -> usize { self.first_live * NOTE_PAGE }
    fn retired_range(&mut self) -> Option<(usize, usize)> { self.retired.pop_front() }
}

impl From<Vec<NoteSegment>> for NoteWindow {
    fn from(notes: Vec<NoteSegment>) -> Self { let mut window = Self::default(); window.extend(notes); window }
}
impl std::ops::Index<usize> for NoteWindow {
    type Output = NoteSegment;
    fn index(&self, i: usize) -> &NoteSegment { self.get(i).unwrap() }
}
impl PartialEq for NoteWindow {
    fn eq(&self, other: &Self) -> bool { self.entries().eq(other.entries()) }
}

#[derive(Default)]
struct KeyCompact {
    indices: Vec<usize>,
    starts: Vec<u64>,
    ends: Vec<u64>,
    cursor: usize,
}

/// How flat views fit notes to pixel rows, as the note shader's `row_mode` does, for row queries:
/// each end rounds to the nearest boundary of a row grid fixed in song time (a half toward the
/// start of the song), a whole note keeps at least one row (mode 1) or, under half a row, none
/// (mode 2). Mode 0 draws exact extents (perspective).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RowGrid { px: f64, mode: u32 }

impl RowGrid {
    const EXACT: Self = Self { px: 1.0, mode: 0 };

    /// Microseconds per row of a view `height_time` seconds over `height_px` rows (the GPU's `row_us`).
    pub(crate) fn new(height_time: f32, height_px: u32, mode: u32) -> Self {
        Self { px: height_time.max(1e-6) as f64 * 1e6 / height_px.max(1) as f64, mode }
    }

    /// A decoded note rounded to its rows, before hiding covered notes cuts it into pieces (cutting
    /// first would let a newer note's rounded row overlap an older note's exposed piece). Its start
    /// moves into the first 0.4 of its row, in order of where it was, so the order of notes is kept;
    /// its end moves to its row boundary. Both round back to the same rows in the shader. None: not
    /// drawn (mode 2, under half a row).
    fn snap(&self, note: &NoteSegment) -> Option<NoteSegment> {
        let px = self.px;
        let (first, last) = self.rows(note).map(|(f, l)| (f as f64, l as f64))?;
        let into = (note.start_us as f64 / px - (first - 0.5)).clamp(0.0, 1.0); // where in the row's span it started
        Some(NoteSegment { start_us: ((first + 0.4 * into) * px).round() as u64, end_us: (last * px).round() as u64, ..*note })
    }

    /// The rows a note covers, `first..last`. None: not drawn (mode 2, under half a row).
    fn rows(&self, note: &NoteSegment) -> Option<(u64, u64)> {
        let (s, e) = (note.start_us as f64 / self.px, rendered_end(note) as f64 / self.px);
        if self.mode == 2 && e - s < 0.5 { return None; }
        let first = self.first_row(note.start_us);
        Some((first, ((e - 0.5).ceil() as u64).max(first + 1)))
    }

    /// The first row of a note that starts at `us`.
    fn first_row(&self, us: u64) -> u64 { (us as f64 / self.px - 0.5).ceil() as u64 }

    /// The row at the keyboard line at `now_us` (see `snap_to_row`).
    fn row_at(&self, now_us: u64) -> u64 { (now_us as f64 / self.px).floor() as u64 }

    /// A chunk boundary for `snap`ped decoding at or before `t` (and after `after`): just past half a
    /// row before a boundary, so every note decoded before it snaps before it, and every note after it
    /// snaps after everything before.
    fn split(&self, t: u64, after: u64) -> u64 {
        let px = self.px;
        let at = |r: f64| ((r + 0.5) * px).ceil() as u64;
        let mut r = (t as f64 / px - 0.5).floor();
        while r > 0.0 && at(r) > t { r -= 1.0; }
        while at(r) <= after { r += 1.0; }
        at(r)
    }

    /// Microseconds a drawn row edge may sit from where `extent` computes it: f32 on the GPU.
    fn slack(&self) -> f64 { 2.0 + self.px * 2e-3 }

    /// How far a drawn extent reaches: before a note's start, after its end, after its start.
    fn reach(&self) -> (u64, u64, u64) {
        if self.mode == 0 { return (0, 0, 0); }
        let edge = (self.px * 0.5 + self.slack() + 2.0).ceil() as u64;
        (edge, edge, (self.px * 1.5 + self.slack() + 2.0).ceil() as u64)
    }

    /// The note's drawn extent in song microseconds: the widest it may be, then what it surely covers.
    fn extent(&self, note: &NoteSegment) -> [[u64; 2]; 2] {
        let end = rendered_end(note);
        if self.mode == 0 { return [[note.start_us, end]; 2]; }
        // Pieces overlap the newer note that cut or exposed them by 2 us (see the note shader).
        let cut_start = note.channel & NO_START_BORDER != 0;
        let cut_end = note.channel & NO_END_BORDER != 0;
        let s = note.start_us as f64 - if cut_start { 2.0 } else { 0.0 };
        let e = end as f64 + if cut_end { 2.0 } else { 0.0 };
        let whole = !cut_start && !cut_end;
        let px = self.px;
        let row = |t: f64| ((t / px - 0.5).ceil() * px).max(0.0);
        let at = |d: f64| {
            let first = row(s + d);
            let last = row(e + d).max(first);
            (first, if whole { last.max(first + px) } else { last })
        };
        let slack = self.slack();
        let (wide_first, sure_last) = (at(-slack).0, at(-slack).1);
        let (sure_first, wide_last) = at(slack);
        let empty = [s as u64, s as u64];
        let len = (e - s) / px;
        let wide = if whole && self.mode == 2 && len < 0.5 - 1e-3 { empty } else { [wide_first.floor() as u64, wide_last.ceil() as u64] };
        let sure = if whole && self.mode == 2 && len < 0.5 + 1e-3 { empty } else { [sure_first.ceil() as u64, sure_last.floor() as u64] };
        [wide, sure]
    }
}

/// A small max-end tree over runs of notes on one key. It finds the latest note
/// covering a row without walking the whole window, including past long notes.
#[derive(Default)]
struct KeyNotes {
    indices: Vec<usize>,
    compact: Option<KeyCompact>,
    prune: bool,
    starts: Vec<u64>,
    end_times: Vec<u64>,
    ends: Vec<u64>,
    tree: Vec<u64>,
    rows: Vec<RowNotes>,
    row_head: usize,
    row_time: u64,
    row_view: (u32, u64, u64),
    added_start: u64,
}

struct RowNotes {
    lo: u64,
    hi: u64,
    expiry: u64,
    first: usize,
    second: usize,
    rest: Vec<usize>,
}

impl Default for RowNotes {
    fn default() -> Self {
        Self { lo: u64::MAX, hi: 0, expiry: 0, first: usize::MAX, second: usize::MAX, rest: Vec::new() }
    }
}

impl RowNotes {
    fn push(&mut self, i: usize) {
        if self.first == usize::MAX { self.first = i; }
        else if self.second == usize::MAX { self.second = i; }
        else { self.rest.push(i); }
    }
}

/// Finished, globally ordered notes appended and indexed in one frame.
const NOTE_BATCH: usize = 300_000;
const DECODE_AHEAD_US: u64 = 10_000_000;
/// A seek decodes only this far past the window itself; the worker fills in the rest,
/// at most `WORKER_CHUNK_US` of song at a time (it all sits in memory until sent).
const SYNC_AHEAD_US: u64 = 250_000;
const WORKER_CHUNK_US: u64 = 50_000;
/// The most a worker far behind the clock steps at once.
const CATCH_UP_US: u64 = 60_000_000;
/// A jump forward of more than this restarts from the seek index instead of catching up.
const SEEK_RESET_US: u64 = 5_000_000;
/// The worker pauses while this many notes wait unread in its channel. Bounding notes, not
/// messages, lets quiet passages build a long lead (up to `DECODE_AHEAD_US`) for dense ones,
/// which a message count did not: a chunk is one message however few notes it holds.
const MAX_QUEUED_NOTES: usize = 4_000_000;

const NOTE_BLOCK: usize = 64;

fn rendered_end(note: &NoteSegment) -> u64 {
    note.end_us.max(note.start_us.saturating_add(100)) // shader's minimum length
}

impl KeyNotes {
    fn push(&mut self, index: usize, note: &NoteSegment) {
        self.added_start = self.added_start.min(note.start_us);
        self.push_time(note);
        self.indices.push(index);
    }

    fn push_time(&mut self, note: &NoteSegment) {
        if self.end_times.len() % NOTE_BLOCK == 0 { self.ends.push(0); }
        let end = self.ends.last_mut().unwrap();
        *end = (*end).max(rendered_end(note));
        self.starts.push(note.start_us);
        self.end_times.push(rendered_end(note));
    }

    fn update_tree(&mut self, first: usize) {
        if self.indices.len() == first { return; }
        let leaves = self.ends.len().next_power_of_two();
        if self.tree.len() < leaves * 2 {
            self.tree = vec![0; leaves * 2];
            self.tree[leaves..leaves + self.ends.len()].copy_from_slice(&self.ends);
            for i in (1..leaves).rev() { self.tree[i] = self.tree[i * 2].max(self.tree[i * 2 + 1]); }
        } else {
            let leaves = self.tree.len() / 2;
            for block in first / NOTE_BLOCK..self.ends.len() {
                let mut i = leaves + block;
                self.tree[i] = self.ends[block];
                while i > 1 {
                    i /= 2;
                    self.tree[i] = self.tree[i * 2].max(self.tree[i * 2 + 1]);
                }
            }
        }
    }

    fn last_block(&self, node: usize, lo: usize, hi: usize, before: usize, time: u64) -> Option<usize> {
        if lo >= before || self.tree[node] < time { return None; }
        if hi - lo == 1 { return Some(lo); }
        let mid = (lo + hi) / 2;
        self.last_block(node * 2 + 1, mid, hi, before, time)
            .or_else(|| self.last_block(node * 2, lo, mid, before, time))
    }

    fn last_block_cert(&self, node: usize, lo: usize, hi: usize, before: usize, time: u64, missed: &mut u64) -> Option<usize> {
        if lo >= before { return None; }
        if self.tree[node] < time { *missed = (*missed).max(self.tree[node]); return None; }
        if hi - lo == 1 { return Some(lo); }
        let mid = (lo + hi) / 2;
        self.last_block_cert(node * 2 + 1, mid, hi, before, time, missed)
            .or_else(|| self.last_block_cert(node * 2, lo, mid, before, time, missed))
    }

    fn covering_cert(&self, mut before: usize, time: u64, missed: &mut u64) -> Option<usize> {
        while before > 0 {
            let block = (before - 1) / NOTE_BLOCK;
            for i in (block * NOTE_BLOCK..before).rev() {
                let end = self.end_times[i];
                if end >= time { return Some(i); }
                *missed = (*missed).max(end);
            }
            let block = self.last_block_cert(1, 0, self.tree.len() / 2, block, time, missed)?;
            before = ((block + 1) * NOTE_BLOCK).min(self.indices.len());
        }
        None
    }

    /// The latest notes that can show at sample `time` (and `guard` around it), as `grid` draws them,
    /// and the span of sample times over which that answer holds.
    fn query_row(&self, window: &NoteWindow, now: u64, window_end: u64, time: u64, guard: u64, grid: RowGrid, row: &mut RowNotes) {
        let lo = time.saturating_sub(guard);
        let hi = time.saturating_add(guard);
        // A drawn extent starts up to `early` before the note and ends up to `late` after it, or
        // `short` after its start (a whole note's one row); see `RowGrid::extent`.
        let (early, late, short_reach) = grid.reach();
        let mut before = self.starts.partition_point(|&start| start <= hi.saturating_add(early));
        row.lo = if before > 0 { self.starts[before - 1].saturating_sub(guard + early) } else { 0 };
        row.hi = window_end.saturating_sub(guard);
        if before < self.starts.len() { row.hi = row.hi.min(self.starts[before].saturating_sub(guard + early)); }
        row.expiry = u64::MAX;
        row.first = usize::MAX;
        row.second = usize::MAX;
        row.rest.clear();
        let mut missed = 0;
        let mut missed_short = 0;
        // Notes starting within `short_reach` of `lo` may reach it however short they are; visit all
        // of them, then only notes whose end reaches it.
        let mut short = before;
        if short_reach > 0 {
            while short > 0 && self.starts[short - 1].saturating_add(short_reach) >= lo { short -= 1; }
            if short > 0 { missed_short = self.starts[short - 1] + short_reach; }
        }
        loop {
            let p = if before > short { before - 1 } else {
                match self.covering_cert(before, lo.saturating_sub(late), &mut missed) { Some(p) => p, None => break }
            };
            let i = self.indices[p];
            let Some(note) = window.get(i) else { before = p; continue; };
            let [widest, sure] = grid.extent(note);
            if widest[0] > hi || widest[1] <= lo || widest[0] >= widest[1] {
                // Can't show here (rounded to other rows), until the band reaches it.
                if widest[0] < widest[1] {
                    if widest[0] > hi { row.hi = row.hi.min(widest[0].saturating_sub(guard)); }
                    else { row.lo = row.lo.max(widest[1].saturating_add(guard)); }
                }
                before = p;
                continue;
            }
            // Past the note's end the answer may change (older notes show again).
            row.hi = row.hi.min(widest[1].saturating_add(guard).saturating_add(1));
            if note.start_us < window_end && note.end_us + NOTE_HOLD_MICROS > now {
                row.push(i);
                row.expiry = row.expiry.min(note.end_us + NOTE_HOLD_MICROS);
                if sure[0] <= lo && sure[1] >= hi {
                    // Covers the whole band: everything older is hidden here.
                    row.lo = row.lo.max(sure[0].saturating_add(guard));
                    row.hi = row.hi.min(sure[1].saturating_sub(guard).saturating_add(1));
                    break;
                }
                if sure[0] > lo { row.hi = row.hi.min(sure[0].saturating_add(guard)); }
                if sure[1] < hi { row.lo = row.lo.max(sure[1].saturating_sub(guard).saturating_add(1)); }
            }
            before = p;
        }
        if missed > 0 { row.lo = row.lo.max(missed.saturating_add(late).saturating_add(guard).saturating_add(1)); }
        if missed_short > 0 { row.lo = row.lo.max(missed_short.saturating_add(guard).saturating_add(1)); }
    }

    fn covering(&self, mut before: usize, time: u64) -> Option<usize> {
        while before > 0 {
            let block = (before - 1) / NOTE_BLOCK;
            for i in (block * NOTE_BLOCK..before).rev() {
                if self.end_times[i] >= time { return Some(i); }
            }
            let block = self.last_block(1, 0, self.tree.len() / 2, block, time)?;
            before = ((block + 1) * NOTE_BLOCK).min(self.indices.len());
        }
        None
    }
}

/// Drops everything drawn from the current song (its notes, decode workers and layers).
fn drop_song_views(visible: &mut VisibleNotes, parallax: &mut parallax::Parallax) {
    *visible = VisibleNotes::default();
    parallax.clear();
}

/// The perspective view's tilted plane (see the note shader): the screen's bottom edge is depth 1
/// and full width; the keyboard line is depth `near`; the top edge is depth `1 / far`, `far` of the
/// screen's width. `far` 0 = off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Perspective {
    pub far: f32,
    pub near: f32,
    /// Blocks view: notes and black keys stand this high (a fraction of the camera's height); 0 = flat.
    pub block: f32,
}

/// Height of note blocks and raised black keys in the Blocks view, as a fraction of the view's
/// height at depth 1 (`1/z` of it at depth z), whatever the far width (see `Perspective::blocks`).
pub(crate) const BLOCK_H: f32 = 0.02;

impl Perspective {
    pub const OFF: Self = Self { far: 0.0, near: 1.0, block: 0.0 };

    /// With the keyboard `keyboard_frac` of the view's height (its top is the keyboard line).
    pub fn new(far: f32, keyboard_frac: f32) -> Self {
        let far = far.clamp(0.1, 0.9);
        Self { far, near: 1.0 / (1.0 - keyboard_frac.clamp(0.0, 0.9) * (1.0 - far)), block: 0.0 }
    }

    pub fn is_on(&self) -> bool { self.far > 0.0 }

    /// With blocks `BLOCK_H` high on screen. In camera heights that is `BLOCK_H (1 - far)`: a wider
    /// far edge is a camera higher above the plane, which would otherwise stretch the blocks.
    pub fn blocks(self) -> Self { Self { block: BLOCK_H * (1.0 - self.far), ..self } }

    /// Height of depth `z` above the screen's bottom edge, as a fraction of the view (top = 1).
    #[cfg(test)]
    pub fn y_total(&self, z: f32) -> f32 { (1.0 - 1.0 / z) / (1.0 - self.far) }

    /// Where key fraction `x` at depth `z` lands: (x, height), as fractions of the view.
    #[cfg(test)]
    pub fn point(&self, x: f32, z: f32) -> (f32, f32) { (0.5 + (x - 0.5) / z, self.y_total(z)) }

    /// `point` raised `h` off the plane (a fraction of the camera's height above it).
    pub fn lift(&self, x: f32, z: f32, h: f32) -> (f32, f32) { (0.5 + (x - 0.5) / z, (1.0 - (1.0 - h) / z) / (1.0 - self.far)) }

    /// Tilts quads drawn flat in `keyboard` (the full width of `view`, its top the keyboard line)
    /// onto the plane: a point `d` of the way down the keyboard sits at depth `near - d (near - 1)`.
    pub fn bend(&self, view: egui::Rect, keyboard: egui::Rect, quads: &mut [pfa::Quad]) {
        for p in quads.iter_mut().flat_map(|q| q.p.iter_mut()) { *p = self.place(view, keyboard, *p, 0.0); }
    }

    /// A flat keyboard point (see `bend`) raised `h` off the plane, on screen.
    fn place(&self, view: egui::Rect, keyboard: egui::Rect, [x, y]: [f32; 2], h: f32) -> [f32; 2] {
        let x = (x - keyboard.left()) / keyboard.width().max(1e-6);
        let d = ((y - keyboard.top()) / keyboard.height().max(1e-6)).clamp(0.0, 1.0);
        let (x, y) = self.lift(x, self.near - d * (self.near - 1.0), h);
        [view.left() + x * view.width(), view.bottom() - y * view.height()]
    }

    /// Black keys standing `block` high, from their flat footprints in `keyboard` and top colours:
    /// per key the side facing the centre, the near end, then the top.
    pub fn raise(&self, view: egui::Rect, keyboard: egui::Rect, keys: &[(egui::Rect, pfa::Rgb)]) -> Vec<pfa::Quad> {
        let at = |x: f32, y: f32, h: f32| self.place(view, keyboard, [x, y], h);
        let dim = |c: pfa::Rgb, f: f32| c.map(|v| (v as f32 * f) as u8);
        let h = self.block;
        keys.iter().flat_map(|&(r, c)| {
            let side = if r.center().x < keyboard.center().x { r.right() } else { r.left() };
            let (t, b, l, rt) = (r.top(), r.bottom(), r.left(), r.right());
            [pfa::Quad { p: [at(side, t, 0.0), at(side, t, h), at(side, b, h), at(side, b, 0.0)], c: [dim(c, 0.5); 4] },
             pfa::Quad { p: [at(l, b, 0.0), at(rt, b, 0.0), at(rt, b, h), at(l, b, h)], c: [dim(c, 0.7); 4] },
             pfa::Quad { p: [at(l, t, h), at(rt, t, h), at(rt, b, h), at(l, b, h)], c: [c; 4] }]
        }).collect()
    }
}

/// Sample time of each screen row (row 0 at the keyboard line): even steps of `height_time /
/// height_px`, or with perspective at the times its rows show (see `Perspective`).
fn row_times(now_us: u64, height_time: f32, height_px: u32, p: Perspective) -> Vec<u64> {
    let height = height_px.max(1) as usize;
    let span = height_time as f64 * 1e6;
    let (far_z, near) = (1.0 / p.far as f64, p.near.max(1.0) as f64);
    let line = (1.0 - 1.0 / near) * far_z / (far_z - 1.0); // the keyboard line's height in the view
    (0..height).map(|row| {
        let y = (row as f64 + 0.5) / height as f64;
        let t = if p.is_on() {
            let y = line + y * (1.0 - line);
            let z = 1.0 / (1.0 - y * (1.0 - 1.0 / far_z));
            (z - near) / (far_z - near) * span
        } else { (row as f64 + 0.5) * (span / height as f64) };
        now_us.saturating_add(t as u64)
    }).collect()
}

/// `now_us` rounded down to a whole pixel row of the time axis. Scrolling by whole rows keeps a
/// shifted row's sample time, so `select_pixels` reuses it; a fractional shift used to move every
/// sample off its cached span, and dense songs re-queried most rows every frame.
pub(crate) fn snap_to_row(now_us: u64, height_time: f32, height_px: u32) -> u64 {
    let px = height_time as f64 * 1e6 / height_px.max(1) as f64;
    ((now_us as f64 / px).floor() * px) as u64
}

fn render_tracks(song: &SongData) -> Vec<bool> {
    render_tracks_in(song, &vec![true; song.midi.tracks.len()])
}

/// Like `render_tracks`, but only among `members`: tracks outside it are disabled and never
/// hide a member (a parallax step draws apart from the others).
fn render_tracks_in(song: &SongData, members: &[bool]) -> Vec<bool> {
    let mut latest = HashMap::new();
    // (by address: identical tracks share their list)
    for (i, refs) in song.midi.tracks.iter().enumerate() { if members[i] { latest.insert(refs.as_ptr(), i); } }
    let mut enabled = vec![false; song.midi.tracks.len()];
    for &i in latest.values() { enabled[i] = true; }
    // Identical packed tracks have identical spans on every key. The last track
    // covers every earlier copy, including equal-start track colours.
    enabled
}

fn decode_notes(song: &SongData, readers: &mut [Place], now_us: u64, reach: u64) -> Decoded {
    decode_tracks(song, readers, now_us, reach, None)
}

fn decode_tracks(song: &SongData, readers: &mut [Place], now_us: u64, reach: u64, enabled: Option<&[bool]>) -> Decoded {
    decode_tracks_from(song, readers, now_us, reach, enabled, None)
}

/// Each enabled track's notes in `[now_us, reach)`, in track order. With `resume`, `readers` start at
/// a seek index snapshot and the long notes from before it are taken from the index.
fn decode_parts(song: &SongData, readers: &mut [Place], now_us: u64, reach: u64, enabled: Option<&[bool]>, resume: Option<&seek::Resume>) -> Vec<Decoded> {
    let tempo = &song.tempo;
    let now_tick = tempo.time_to_tick(now_us);
    let end_tick = tempo.time_to_tick(reach);
    let decode = |reader: &mut ChordReader, track: usize, place: &mut Place, acc: &mut Decoded| {
        if enabled.is_some_and(|mask| !mask[track]) { return; }
        let data = song.midi.track(track);
        // (a note's start and end are looked up one after the other)
        let (mut at_start, mut at_end) = (tempo::TempoHint::default(), tempo::TempoHint::default());
        let base = acc.notes.len();
        // A note as it is drawn (its key comes later), if it isn't over yet.
        let mut segment = |tick: u64, ch: u8, dur: Option<u32>| {
            let end_us = match dur {
                Some(d) => tempo.tick_to_time_with_cache(tick + d as u64, &mut at_end),
                None => tempo.duration_us(),
            };
            (end_us + NOTE_HOLD_MICROS > now_us).then(|| NoteSegment { source: track as u32,
                start_us: tempo.tick_to_time_with_cache(tick, &mut at_start),
                end_us,
                track: song.midi.track_origin[track] as u16,
                channel: ch,
                pitch: 0,
            })
        };
        if let Some(resume) = resume {
            for long in resume.long[track].iter().take_while(|n| n.tick < resume.before) {
                if long.dur().is_some_and(|d| long.tick + (d as u64) < now_tick) { continue; }
                if let Some(note) = segment(long.tick, long.ch, long.dur()) {
                    push_culled(&mut acc.notes, &mut acc.last, base, NoteSegment { pitch: long.key, ..note });
                }
            }
        }
        if place.next_tick(data).is_none_or(|t| t >= end_tick) {
            return; // nothing new in this track (most of the 60,000 in some files)
        }
        reader.read_to(data, place, end_tick, |tick, moment| {
            let Moment::Chords(chords) = moment else { return true };
            for c in chords {
                acc.scanned += c.notes() as usize;
                // Cheap tick check first so fast-forwarding skips finished notes.
                if c.dur().is_some_and(|d| tick + (d as u64) < now_tick) { continue; }
                let Some(note) = segment(tick, c.ch(), c.dur()) else { continue };
                for key in c.keys() { push_culled(&mut acc.notes, &mut acc.last, base, NoteSegment { pitch: key, ..note }); }
            }
            true
        });
    };
    // Indexed collection preserves track order.
    readers.par_iter_mut().enumerate().map_init(ChordReader::default, |reader, (i, place)| {
        let mut acc = Decoded::new(Vec::new());
        decode(reader, i, place, &mut acc);
        acc
    }).collect()
}

/// Notes per key (ascending start, covered ones absorbed) and records scanned. Groups of
/// tracks are bucketed by key in parallel, then each key is joined in group order, so a
/// key sees tracks in order.
fn decode_keys(song: &SongData, readers: &mut [Place], now_us: u64, reach: u64, enabled: Option<&[bool]>, resume: Option<&seek::Resume>) -> (Vec<Vec<NoteSegment>>, usize) {
    let parts = decode_parts(song, readers, now_us, reach, enabled, resume);
    let scanned = parts.iter().map(|p| p.scanned).sum();
    let group = parts.len().div_ceil(64).max(1);
    let groups: Vec<Vec<Vec<NoteSegment>>> = parts.par_chunks(group).map(|tracks| {
        let mut keys: Vec<Vec<NoteSegment>> = vec![Vec::new(); crate::KEYS];
        for t in tracks { for &n in &t.notes { keys[n.pitch as usize].push(n); } }
        keys
    }).collect();
    drop(parts); // the per-key copies replace them; don't hold both
    let keys = (0..crate::KEYS).into_par_iter().map(|k| {
        let mut v = Vec::with_capacity(groups.iter().map(|g| g[k].len()).sum());
        for g in &groups { v.extend_from_slice(&g[k]); }
        v.sort_by_key(|n| n.start_us); // stable: ties keep track order
        let (mut w, mut last) = (0, usize::MAX);
        for r in 0..v.len() {
            let note = v[r];
            if last == usize::MAX || !note.absorb(&mut v[last]) {
                v[w] = note;
                last = w;
                w += 1;
            }
        }
        v.truncate(w);
        v
    }).collect();
    (keys, scanned)
}

/// Every enabled track's notes in `[now_us, reach)`, sorted by start.
fn decode_tracks_from(song: &SongData, readers: &mut [Place], now_us: u64, reach: u64, enabled: Option<&[bool]>, resume: Option<&seek::Resume>) -> Decoded {
    let parts = decode_parts(song, readers, now_us, reach, enabled, resume);
    let mut out = Decoded::new(Vec::new());
    out.scanned = parts.iter().map(|p| p.scanned).sum();
    out.notes.reserve(parts.iter().map(|p| p.notes.len()).sum());
    for part in parts { out.notes.extend(part.notes); }
    out.notes.par_sort_by_key(|n| n.start_us);
    let mut last = [usize::MAX; crate::KEYS];
    let mut w = 0;
    for r in 0..out.notes.len() {
        let note = out.notes[r];
        let k = note.pitch as usize;
        if last[k] == usize::MAX || !note.absorb(&mut out.notes[last[k]]) {
            out.notes[w] = note;
            last[k] = w;
            w += 1;
        }
    }
    out.notes.truncate(w);
    out
}

type NoteId = (u64, u32, u8, u8);

fn note_id(note: &NoteSegment) -> NoteId {
    (note.start_us, note.source, note.channel(), note.pitch)
}

/// A note sounding on a key. `Ord` is what is drawn on top: later start, then later track.
#[derive(Clone, Copy)]
struct Layer {
    note: NoteSegment,
    seq: u32,
}

impl Layer {
    fn rank(&self) -> (u64, u32, u32) { (self.note.start_us, self.note.source, self.seq) }
}
impl PartialEq for Layer { fn eq(&self, other: &Self) -> bool { self.rank() == other.rank() } }
impl Eq for Layer {}
impl PartialOrd for Layer { fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) } }
impl Ord for Layer { fn cmp(&self, other: &Self) -> std::cmp::Ordering { self.rank().cmp(&other.rank()) } }

/// The part of a key's timeline currently on top, begun at `start`.
struct OpenSegment {
    start: u64,
    top: Layer,
    /// Already sent (with a provisional end), so later changes are updates.
    emitted: bool,
}

/// One key's sounding notes and visible segment, carried from chunk to chunk.
#[derive(Default)]
struct FlattenKey {
    active: std::collections::BinaryHeap<Layer>,
    open: Option<OpenSegment>,
    /// Latest start and end ever pushed to `active`: upper bounds for what is still in it.
    max_start: u64,
    max_end: u64,
}

impl OpenSegment {
    fn segment(&self, end: u64, key: u8) -> NoteSegment {
        let note = self.top.note;
        let mut flags = 0;
        if self.start != note.start_us { flags |= NO_START_BORDER; }
        if end != note.end_us { flags |= NO_END_BORDER; }
        // `source` is the track while decoding; a flattened segment has no use for it (it
        // is unique by start on its key) and carries the whole note's length instead, so
        // the shader can still darken the pieces of a note that is thin.
        let whole = (note.end_us - note.start_us).min(u32::MAX as u64) as u32;
        NoteSegment { start_us: self.start, end_us: end, channel: note.channel() | flags, pitch: key, source: whole, ..note }
    }
}

impl FlattenKey {
    /// Sweep this key through every event before `horizon`. `starts` are the notes that
    /// begin in the chunk, in drawing order. Whatever is on top of the key at any moment
    /// is a segment; the rest is hidden and never leaves the worker. A segment still open
    /// at `horizon` is sent ending there and extended by later chunks.
    fn sweep(&mut self, key: u8, starts: &[NoteSegment], seq: u32, horizon: u64, now: u64,
             notes: &mut Vec<NoteSegment>, updates: &mut Vec<NoteSegment>) {
        let mut i = 0;
        loop {
            let ends = self.open.as_ref().map(|open| open.top.note.end_us);
            let begins = starts.get(i).map(|n| n.start_us);
            let t = match (ends, begins) {
                (Some(e), Some(b)) => e.min(b),
                (Some(t), None) | (None, Some(t)) => t,
                (None, None) => break,
            };
            if t >= horizon { break; }
            while let Some(n) = starts.get(i).filter(|n| n.start_us == t) {
                // A note of no length is still drawn, at the shader's minimum length.
                let end = rendered_end(n);
                // Starting later and ending no sooner than everything in the heap covers all of
                // it for good. Dead layers otherwise sit under a long note until it ends, then
                // pop in one go (hundreds of ms in a dense passage) and hold memory meanwhile.
                if n.start_us > self.max_start && end >= self.max_end { self.active.clear(); self.max_end = 0; }
                self.max_start = self.max_start.max(n.start_us);
                self.max_end = self.max_end.max(end);
                self.active.push(Layer { note: NoteSegment { end_us: end, ..*n }, seq: seq + i as u32 });
                i += 1;
            }
            while self.active.peek().is_some_and(|l| l.note.end_us <= t) { self.active.pop(); }
            if let Some(open) = self.open.take() {
                if t > open.start {
                    let segment = open.segment(t, key);
                    if open.emitted { updates.push(segment); }
                    else if t + NOTE_HOLD_MICROS > now { notes.push(segment); }
                }
            }
            self.open = self.active.peek().map(|&top| OpenSegment { start: t, top, emitted: false });
        }
        if let Some(open) = &mut self.open {
            let segment = open.segment(horizon, key);
            if open.emitted { updates.push(segment); }
            else if horizon + NOTE_HOLD_MICROS > now { notes.push(segment); open.emitted = true; }
        }
    }
}

/// Turn a chunk of decoded notes (sorted by start) into the visible segments of every key.
fn flatten_chunk(keys: &mut [FlattenKey], decoded: Decoded, horizon: u64, now: u64) -> Decoded {
    let mut buckets: Vec<Vec<NoteSegment>> = vec![Vec::new(); keys.len()];
    for note in decoded.notes { buckets[note.pitch as usize].push(note); }
    flatten_buckets(keys, buckets, decoded.scanned, horizon, now)
}

/// `flatten_chunk` for notes already split per key, each ascending in start.
fn flatten_buckets(keys: &mut [FlattenKey], buckets: Vec<Vec<NoteSegment>>, scanned: usize, horizon: u64, now: u64) -> Decoded {
    let first = buckets.iter().map(Vec::len).sum();
    let parts: Vec<_> = keys.par_iter_mut().zip(buckets.par_iter()).enumerate().map(|(key, (state, starts))| {
        let (mut notes, mut updates) = (Vec::new(), Vec::new());
        state.sweep(key as u8, starts, 0, horizon, now, &mut notes, &mut updates);
        (notes, updates)
    }).collect();
    let mut out = Decoded::new(Vec::with_capacity(first));
    out.scanned = scanned;
    for (notes, updates) in parts { out.notes.extend(notes); out.updates.extend(updates); }
    out.notes.par_sort_by_key(|n| n.start_us);
    out
}

/// Puts this thread, which draws, above normal, with a few threads as high to split a frame's work
/// with (from here on its rayon calls run on them). A synth that renders on every core (SVMS does)
/// took the core from one of 20 helpers in most frames, and the frame waited ~30 ms for it.
fn draw_threads() {
    player::raise_thread_priority();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).use_current_thread()
        .thread_name(|i| format!("draw-{i}")).start_handler(|_| player::raise_thread_priority()).build();
    std::mem::forget(pool); // for as long as the thread runs
}

/// The threads that decode notes ahead of the playhead: one pool for every worker (parallax runs one
/// per speed step) and the strip's painter.
fn decode_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| rayon::ThreadPoolBuilder::new()
        .num_threads(std::thread::available_parallelism().map_or(1, |n| n.get().min(4)))
        .thread_name(|i| format!("note-decode-{i}"))
        .build().expect("note decode pool"))
}

struct NoteBatch {
    generation: u64,
    notes: Vec<NoteSegment>,
    updates: Vec<NoteSegment>,
    decoded_end: u64,
    through: u64,
}

struct DecodeWorker {
    now: Arc<AtomicU64>,
    target: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    receiver: std::sync::mpsc::Receiver<NoteBatch>,
    /// Notes sent and not yet received (see `MAX_QUEUED_NOTES`).
    queued: Arc<AtomicUsize>,
    pending: Option<NoteBatch>,
    song: Arc<SongData>,
    thread: std::thread::Thread,
}

impl Drop for DecodeWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.unpark();
        // Dropping the receiver cancels a blocked send; never join in a frame.
    }
}

impl DecodeWorker {
    /// `flatten`: hide covered notes, after rounding them to rows (see `RowGrid::snap`).
    fn new(song: Arc<SongData>, mut readers: Vec<Place>, through: u64, generation: u64, mut flatten: Option<(Vec<FlattenKey>, Option<RowGrid>)>, prepared: Vec<NoteSegment>, enabled: Vec<bool>) -> Self {
        let now = Arc::new(AtomicU64::new(0));
        let target = Arc::new(AtomicU64::new(through));
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = std::sync::mpsc::channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let worker_queued = queued.clone();
        let (worker_now, worker_target, worker_stop, worker_song) =
            (now.clone(), target.clone(), stop.clone(), song.clone());
        let handle = std::thread::Builder::new().name("note-decode".into()).spawn(move || {
            let mut through = through;
            let mut prepared = prepared.into_iter().peekable();
            let push = |batch: NoteBatch| {
                worker_queued.fetch_add(batch.notes.len() + batch.updates.len(), Ordering::AcqRel);
                sender.send(batch)
            };
            loop {
                let notes = prepared.by_ref().take(NOTE_BATCH).collect();
                let watermark = prepared.peek().map_or(through, |n| n.start_us);
                if push(NoteBatch { generation, notes, updates: Vec::new(), decoded_end: through, through: watermark }).is_err() { return; }
                if prepared.peek().is_none() { break; }
                if worker_stop.load(Ordering::Acquire) { return; }
            }
            while !worker_stop.load(Ordering::Acquire) {
                let now = worker_now.load(Ordering::Acquire);
                // Behind the clock (after a seek or a stall) what has ended is dropped, so one big
                // step to the clock costs no memory and skips the per-chunk work of ~1 ms on a
                // file with thousands of tracks.
                let mut reach = through.saturating_add(WORKER_CHUNK_US);
                if reach < now { reach = now.min(through.saturating_add(CATCH_UP_US)); }
                let reach = reach.min(worker_target.load(Ordering::Acquire));
                let reach = match &flatten { Some((_, Some(g))) if reach > through => g.split(reach, through), _ => reach };
                if reach <= through || worker_queued.load(Ordering::Acquire) > MAX_QUEUED_NOTES {
                    // `advance` unparks the worker every frame, so idle workers (64 in parallax) can sleep long.
                    std::thread::park_timeout(Duration::from_millis(50));
                    continue;
                }
                let decoded = decode_pool().install(|| {
                    match &mut flatten {
                        Some((keys, snap)) => {
                            let (mut buckets, scanned) = decode_keys(&worker_song, &mut readers, now, reach, Some(&enabled), None);
                            if let Some(g) = snap {
                                for bucket in &mut buckets { *bucket = bucket.iter().filter_map(|n| g.snap(n)).collect(); }
                            }
                            flatten_buckets(keys, buckets, scanned, reach, now)
                        }
                        None => decode_tracks(&worker_song, &mut readers, now, reach, Some(&enabled)),
                    }
                });
                if worker_stop.load(Ordering::Acquire) { break; }
                let mut updates = decoded.updates.into_iter().peekable();
                while updates.peek().is_some() {
                    let batch = updates.by_ref().take(NOTE_BATCH).collect();
                    if push(NoteBatch { generation, notes: Vec::new(), updates: batch, decoded_end: reach, through }).is_err() { return; }
                }
                let mut notes = decoded.notes.into_iter().peekable();
                loop {
                    let batch: Vec<_> = notes.by_ref().take(NOTE_BATCH).collect();
                    let watermark = notes.peek().map_or(reach, |n| n.start_us);
                    if push(NoteBatch { generation, notes: batch, updates: Vec::new(), decoded_end: reach, through: watermark }).is_err() { return; }
                    if notes.peek().is_none() { break; }
                    if worker_stop.load(Ordering::Acquire) { return; }
                }
                through = reach;
            }
        }).expect("note decode worker");
        Self { now, target, stop, receiver, queued, pending: None, song, thread: handle.thread().clone() }
    }
}

#[derive(Clone, Copy)]
struct InstanceSlot {
    id: u32,
    version: u32,
}

impl InstanceSlot {
    const EMPTY: Self = Self { id: u32::MAX, version: 0 };
}

/// Slots by note ID, in page-sized chunks allocated on first write: most notes are never
/// drawn, and a flat Vec's doubling cost 50-100 ms at tens of millions of IDs.
#[derive(Default)]
struct SlotStore(Vec<Option<Box<[InstanceSlot; NOTE_PAGE]>>>);

impl SlotStore {
    fn get(&self, i: usize) -> Option<InstanceSlot> { self.0.get(i / NOTE_PAGE)?.as_ref().map(|c| c[i % NOTE_PAGE]) }
    fn free_chunk(&mut self, i: usize) { if let Some(c) = self.0.get_mut(i / NOTE_PAGE) { *c = None; } }
}
impl std::ops::Index<usize> for SlotStore {
    type Output = InstanceSlot;
    fn index(&self, i: usize) -> &InstanceSlot {
        self.0.get(i / NOTE_PAGE).and_then(|c| c.as_ref()).map_or(&InstanceSlot::EMPTY, |c| &c[i % NOTE_PAGE])
    }
}
impl std::ops::IndexMut<usize> for SlotStore {
    fn index_mut(&mut self, i: usize) -> &mut InstanceSlot {
        if self.0.len() <= i / NOTE_PAGE { self.0.resize_with(i / NOTE_PAGE + 1, || None); }
        &mut self.0[i / NOTE_PAGE].get_or_insert_with(|| vec![InstanceSlot::EMPTY; NOTE_PAGE].into_boxed_slice().try_into().ok().unwrap())[i % NOTE_PAGE]
    }
}

/// Notes on screen. Each note is decoded from the packed tracks once, when it enters
/// the window, and dropped once it has finished.
struct VisibleNotes {
    time_us: u64,
    collapse_overlaps: bool,
    /// The note shader's `row_mode` for flat views (see `RowGrid`).
    row_mode: u32,
    /// Notes are rounded to these rows before hiding covered notes cuts them (`RowGrid::snap`); and a
    /// new grid waiting to settle (dragging the note speed would otherwise decode again every frame).
    snap: Option<RowGrid>,
    snap_pending: Option<(Option<RowGrid>, Instant)>,
    max_instances: usize,
    note_indices: HashMap<NoteId, usize>,
    worker: Option<DecodeWorker>,
    generation: u64,
    through: u64,
    window: NoteWindow,
    /// Notes decoded last frame (after culling), and records looked at, to decide
    /// whether decoding is worth parallelizing.
    last_batch: usize,
    last_scanned: usize,
    /// Notes in `window` after the last sweep of finished ones, and frames since.
    alive: usize,
    frames_since_sweep: u32,
    keys: [KeyNotes; crate::KEYS],
    indexed: usize,
    compact_from: usize,
    max_len_us: u64,
    total_len_us: u64,
    selected: Vec<usize>,
    selection: Vec<usize>,
    selected_bits: Vec<AtomicU64>,
    /// One bit per word of `selected_bits`, so a frame visits only words that were set.
    selected_summary: Vec<AtomicU64>,
    instance_dirty: bool,
    instance_ring_id: u64,
    instance_slots: SlotStore,
    retired_slots: Vec<InstanceSlot>,
    instance_style: Option<(bool, bool)>,
    revision: u64,
    instance_revision: u64,
    instance_height_time: u32,
    instance_expiry: u64,
    /// Keyboard, row queries, bitset collection, instance packing.
    build_profile: [Duration; 6],
    row_counts: [usize; 2],
    /// Notes the last sparse frame drew; usize::MAX until one has (see `dense`).
    last_visible: usize,
    /// Where the last `advance` spent its time (for `FrameLog`).
    timing: AdvanceTimes,
    /// Tracks to draw (a parallax step's); None = every track (`render_tracks`).
    tracks: Option<Arc<[bool]>>,
    /// The last frame's time: a key lights for any note that started since, however short.
    keys_lit_us: u64,
}

impl Default for VisibleNotes {
    fn default() -> Self {
        Self {
            time_us: 0, collapse_overlaps: true, row_mode: 1, snap: None, snap_pending: None, max_instances: 1_048_576, note_indices: HashMap::new(), worker: None, generation: 0, through: 0, window: NoteWindow::default(), last_batch: 0,
            last_scanned: 0, alive: 0, frames_since_sweep: 0,
            keys: std::array::from_fn(|_| KeyNotes::default()), indexed: 0, compact_from: 0, max_len_us: 0, total_len_us: 0,
            selected: Vec::new(), selection: Vec::new(), selected_bits: Vec::new(), selected_summary: Vec::new(),
            instance_dirty: false, instance_ring_id: 0, instance_slots: SlotStore::default(), retired_slots: Vec::new(), instance_style: None, revision: 0, instance_revision: 0, instance_height_time: 0, instance_expiry: 0,
            build_profile: [Duration::ZERO; 6],
            row_counts: [0; 2],
            last_visible: usize::MAX,
            timing: AdvanceTimes::default(),
            tracks: None,
            keys_lit_us: 0,
        }
    }
}

#[derive(Default, Clone, Copy)]
struct AdvanceTimes {
    retain: Duration,
    decode: Duration,
    sort: Duration,
    cull: Duration,
}

impl VisibleNotes {
    /// Hand the slot back; applied to the ring at the start of the next build.
    fn release_slot(&mut self, slot: InstanceSlot) {
        if slot.id != u32::MAX { self.retired_slots.push(slot); }
    }

    fn cache_instance(&mut self, i: usize, ring: &mut gpu::InstanceRing, note: gpu::NoteInstance, expiry: u64) {
        let id = ring.push(note, expiry);
        self.instance_slots[i] = InstanceSlot { id, version: ring.version(id) };
    }

    /// Length of the note a window entry belongs to (see `OpenSegment::segment`), or 0 when not flattened.
    fn whole_us(&self, note: &NoteSegment) -> u64 {
        if self.collapse_overlaps { note.source as u64 } else { 0 } // 0: measure the clamped quad
    }

    /// Where the keyboard's look back starts: the last frame, unless that was a jump away.
    fn lit_since(&self, now_us: u64) -> u64 {
        if self.keys_lit_us <= now_us && now_us - self.keys_lit_us <= 100_000 { self.keys_lit_us } else { now_us }
    }

    fn set_collapse(&mut self, enabled: bool) {
        if self.collapse_overlaps != enabled {
            *self = Self { collapse_overlaps: enabled, row_mode: self.row_mode, snap: self.snap, max_instances: self.max_instances, generation: self.generation.wrapping_add(1),
                tracks: self.tracks.clone(), ..Default::default() };
        }
    }

    /// Rows to round notes to before hiding covered notes (None: exact extents, or not hiding).
    /// A change waits until it has held for a moment unless `now`, then decodes the window again.
    pub(crate) fn set_snap(&mut self, grid: Option<RowGrid>, now: bool) {
        let grid = grid.filter(|g| self.collapse_overlaps && g.mode != 0);
        if grid == self.snap { self.snap_pending = None; return; }
        let settled = match self.snap_pending {
            Some((pending, since)) if pending == grid => since.elapsed() >= Duration::from_millis(300),
            _ => { self.snap_pending = Some((grid, Instant::now())); false }
        };
        if now || settled || self.window.len() == 0 {
            *self = Self { collapse_overlaps: self.collapse_overlaps, row_mode: self.row_mode, snap: grid, max_instances: self.max_instances,
                generation: self.generation.wrapping_add(1), tracks: self.tracks.clone(), ..Default::default() };
        }
    }

    /// Drops the notes and the worker, keeping the settings: another way of drawing is in use.
    fn rest(&mut self) {
        if self.worker.is_some() {
            *self = Self { collapse_overlaps: self.collapse_overlaps, row_mode: self.row_mode, max_instances: self.max_instances,
                generation: self.generation.wrapping_add(1), ..Default::default() };
        }
    }

    fn set_max_instances(&mut self, max: usize) {
        if self.max_instances != max {
            *self = Self { max_instances: max, collapse_overlaps: self.collapse_overlaps, row_mode: self.row_mode, snap: self.snap,
                generation: self.generation.wrapping_add(1), tracks: self.tracks.clone(), ..Default::default() };
        }
    }

    fn set_tracks(&mut self, tracks: Option<Arc<[bool]>>) {
        if self.tracks != tracks {
            *self = Self { max_instances: self.max_instances, collapse_overlaps: self.collapse_overlaps, row_mode: self.row_mode, snap: self.snap,
                generation: self.generation.wrapping_add(1), tracks, ..Default::default() };
        }
    }

    fn advance(&mut self, song: &Arc<SongData>, now_us: u64, window_end: u64, _px_us: u64) {
        // Only a rewind or another song starts over. A forward jump, or a frame that stalled for
        // over a second, is just a big step: the worker skips what has already ended. Rescanning
        // from the song's start on every such frame made each rescan stall the next one too.
        // With a seek index a restart is cheap, so a big jump takes it; without one, catching up costs less.
        let reset = now_us < self.time_us
            || (song.seek.get().is_some() && now_us - self.time_us > SEEK_RESET_US)
            || self.worker.as_ref().is_some_and(|w| !Arc::ptr_eq(&w.song, song));
        if reset {
            let generation = self.generation.wrapping_add(1);
            *self = Self { generation, collapse_overlaps: self.collapse_overlaps, row_mode: self.row_mode, snap: self.snap,
                max_instances: self.max_instances, tracks: self.tracks.clone(), ..Default::default() };
        }
        self.time_us = now_us;
        for key in &mut self.keys { key.added_start = u64::MAX; }
        self.timing.retain = Duration::ZERO;
        self.frames_since_sweep = self.frames_since_sweep.wrapping_add(1);
        let t0 = Instant::now();
        self.timing.decode = Duration::ZERO;
        self.timing.sort = Duration::ZERO;
        self.last_batch = 0;
        if self.worker.is_none() {
            let resume = song.seek.get().and_then(|index| index.resume(song.tempo.time_to_tick(now_us)));
            let mut readers = resume.as_ref().map_or_else(|| vec![Place::default(); song.midi.tracks.len()], |r| r.readers.to_vec());
            let enabled = self.tracks.as_deref().map_or_else(|| render_tracks(song), <[bool]>::to_vec);
            let mut flatten = self.collapse_overlaps.then(|| (0..crate::KEYS).map(|_| FlattenKey::default()).collect::<Vec<_>>());
            let snap = self.snap.filter(|_| flatten.is_some());
            let reach = window_end.saturating_add(SYNC_AHEAD_US);
            let reach = snap.map_or(reach, |g| g.split(reach, 0));
            // (from a thread of its own, so on every core: the drawing thread has only a few, see `draw_threads`)
            let mut decoded = std::thread::scope(|s| s.spawn(|| decode_tracks_from(song, &mut readers, now_us, reach, Some(&enabled), resume.as_ref()))
                .join().expect("note decode"));
            if let Some(g) = snap { decoded.notes = decoded.notes.iter().filter_map(|n| g.snap(n)).collect(); }
            if let Some(keys) = &mut flatten { decoded = flatten_chunk(keys, decoded, reach, now_us); }
            let cutoff = song.tempo.tick_to_time_with_cache(song.tempo.time_to_tick(window_end), &mut Default::default());
            let first_future = decoded.notes.partition_point(|n| n.start_us < cutoff);
            let prepared = decoded.notes.split_off(first_future);
            let mut sizes = [0usize; crate::KEYS];
            for note in decoded.notes.iter().chain(&prepared) { sizes[note.pitch as usize] += 1; }
            for (key, size) in self.keys.iter_mut().zip(sizes) {
                let size = size.saturating_mul(2);
                key.indices.reserve(size.saturating_sub(key.indices.len()));
                key.starts.reserve(size.saturating_sub(key.starts.len()));
                key.end_times.reserve(size.saturating_sub(key.end_times.len()));
            }
            let expected = (decoded.notes.len() + prepared.len()).saturating_mul(2);
            if self.collapse_overlaps {
                let open = decoded.notes.iter().chain(&prepared).filter(|n| n.end_us.saturating_add(1) >= reach).count();
                self.note_indices.reserve(open.saturating_mul(2));
            }
            self.selected_bits.reserve(expected.div_ceil(64).saturating_sub(self.selected_bits.len()));

            self.last_scanned = decoded.scanned;
            self.last_batch = decoded.notes.len();
            if self.collapse_overlaps {
                for (i, n) in decoded.notes.iter().enumerate() {
                    if n.end_us.saturating_add(1) >= reach { self.note_indices.insert(note_id(n), self.window.len() + i); }
                }
            }
            self.window.extend(decoded.notes);
            self.through = window_end;
            self.worker = Some(DecodeWorker::new(song.clone(), readers, reach, self.generation, flatten.map(|keys| (keys, snap)), prepared, enabled));
        }
        let mut worker = self.worker.take().unwrap();
        worker.now.store(now_us, Ordering::Release);
        worker.target.store(window_end.saturating_add(DECODE_AHEAD_US), Ordering::Release);
        worker.thread.unpark();
        // Keep taking batches until the window is covered (bounded by NOTE_BATCH below):
        // stopping after one left whole batches of in-window notes for the next frame.
        while self.last_batch == 0 || self.through < window_end {
            let urgent = self.through < now_us.saturating_add(100_000).min(window_end);
            let batch = worker.pending.take().or_else(|| {
                let batch = if urgent { worker.receiver.recv().ok() } else { worker.receiver.try_recv().ok() };
                if let Some(b) = &batch {
                    worker.queued.fetch_sub(b.notes.len() + b.updates.len(), Ordering::AcqRel);
                    worker.thread.unpark(); // room in the queue again
                }
                batch
            });
            let Some(mut batch) = batch else { break };
            if batch.generation != self.generation { continue; }
            if !urgent && batch.notes.first().is_some_and(|n| n.start_us >= window_end) {
                worker.pending = Some(batch);
                break;
            }
            let cutoff = song.tempo.tick_to_time_with_cache(song.tempo.time_to_tick(window_end), &mut Default::default());
            let entered = batch.notes.partition_point(|n| n.start_us < cutoff);
            if entered < batch.notes.len() {
                let tail = batch.notes.split_off(entered);
                let through = tail[0].start_us;
                worker.pending = Some(NoteBatch { generation: batch.generation,
                    notes: tail, updates: Vec::new(), decoded_end: batch.decoded_end, through: batch.through });
                batch.through = through;
                if batch.notes.is_empty() && batch.updates.is_empty() { break; }
            }
            if !urgent && self.last_batch + batch.notes.len() + batch.updates.len() > NOTE_BATCH {
                worker.pending = Some(batch);
                break;
            }
            self.last_batch += batch.notes.len() + batch.updates.len();
            for note in batch.updates {
                if let Some(&i) = self.note_indices.get(&note_id(&note)) {
                    let Some(old) = self.window.get(i).copied() else { continue; };
                    let key = &mut self.keys[note.pitch as usize];
                    // Updates are rare; a binary search over the key's ascending indices finds it.
                    let p = key.indices.binary_search(&i).ok();
                    if let Some(p) = p {
                        key.end_times[p] = rendered_end(&note);
                        let block = p / NOTE_BLOCK;
                        key.ends[block] = key.end_times[block * NOTE_BLOCK..((block + 1) * NOTE_BLOCK).min(key.end_times.len())]
                            .iter().copied().max().unwrap_or(0);
                        let mut node = key.tree.len() / 2 + block;
                        key.tree[node] = key.ends[block];
                        while node > 1 {
                            node /= 2;
                            key.tree[node] = key.tree[node * 2].max(key.tree[node * 2 + 1]);
                        }
                    }
                    // An extension only changes rows from the old end on; using its start
                    // threw away every cached row after it (~40 ms once a second).
                    key.added_start = key.added_start.min(rendered_end(&old));
                    self.total_len_us = self.total_len_us.saturating_add(note.end_us.saturating_sub(old.end_us));
                    self.max_len_us = self.max_len_us.max(note.end_us - note.start_us);
                    self.window.replace(i, note);
                    if let Some(compact) = &mut key.compact {
                        if let Ok(p) = compact.indices.binary_search(&i) { compact.ends[p] = rendered_end(&note); }
                    }
                    if let Some(slot) = self.instance_slots.get(i).filter(|s| s.id != u32::MAX) {
                        self.release_slot(slot);
                        self.instance_slots[i] = InstanceSlot::EMPTY;
                    }
                    self.instance_dirty = true;
                    self.instance_expiry = 0;
                }
            }
            if self.collapse_overlaps {
                for (i, n) in batch.notes.iter().enumerate() {
                    if n.end_us.saturating_add(1) >= batch.decoded_end { self.note_indices.insert(note_id(n), self.window.len() + i); }
                }
            }
            self.window.extend(batch.notes);
            self.through = batch.through;
        }
        self.worker = Some(worker);
        self.timing.decode = t0.elapsed();
        let t0 = Instant::now();
        if self.last_batch > 0 { self.revision = self.revision.wrapping_add(1); }
        let retain = Instant::now();
        // Notes that ended since the last frame stay one more, for the keyboard (see `lit_since`).
        let (pitches, len_us) = self.window.expire(self.lit_since(now_us));
        // Expired notes leave the total: it only grew before, so after seconds of a dense song with a
        // short view (0.05 s) every frame took the row step, ~13 ms on an HD 4000 laptop, for ~20k notes.
        self.total_len_us = self.total_len_us.saturating_sub(len_us);
        for (k, key) in self.keys.iter_mut().enumerate() {
            if pitches[k / 64] & (1 << (k % 64)) != 0 { key.prune = true; }
        }
        // An expired page's instance slots expire in the ring at the same moment (end +
        // hold), so nothing is released per note: visiting every slot of every page made the
        // frame a dense passage ends in (millions of notes at once) cost ~70 ms.
        while let Some((_, end)) = self.window.retired_range() {
            if end % NOTE_PAGE == 0 { self.instance_slots.free_chunk(end - 1); } // page fully retired
        }
        // The open-note map is looked up only by id; drop entries of expired pages in bulk.
        if self.frames_since_sweep % 60 == 0 {
            let window = &self.window;
            self.note_indices.retain(|_, &mut i| window.get(i).is_some());
        }
        self.alive = self.window.live;
        self.timing.retain = retain.elapsed();
        // Fully index the received batch so the exact pixel selector stays cheap.
        self.index_notes(self.indexed);
        // A pass walks every entry, so a fixed budget lets dead entries pile up to several
        // times the live ones when notes enter fast; scale with the index instead.
        let entries: usize = self.keys.iter().map(|k| k.indices.len()).sum();
        // Only while stale entries exceed half the live ones.
        if entries > self.window.live + self.window.live / 2 {
            self.compact_keys((entries / 128).clamp(50_000, 250_000));
        }
        self.timing.cull = t0.elapsed();
    }

    fn compact_keys(&mut self, mut budget: usize) {
        let window = &mut self.window;
        // Resume where the last frame ran out: restarting at key 0 starved the high keys,
        // since a finished key is re-armed by the next expiring page.
        for n in 0..KEYS {
            let k = (self.compact_from + n) % KEYS;
            if budget == 0 { self.compact_from = k; break; }
            let key = &mut self.keys[k];
            if key.compact.is_none() && key.prune {
                key.prune = false;
                // Room for the notes still arriving while it runs, and after (see `trim` below).
                let room = key.indices.len() * 2;
                key.compact = Some(KeyCompact {
                    indices: Vec::with_capacity(room), starts: Vec::with_capacity(room),
                    ends: Vec::with_capacity(room), cursor: 0,
                });
            }
            let Some(compact) = &mut key.compact else { continue };
            let end = key.indices.len().min(compact.cursor + budget);
            budget -= end - compact.cursor;
            for p in compact.cursor..end {
                let i = key.indices[p];
                if let Some(note) = window.get(i).copied() {
                    compact.indices.push(i);
                    compact.starts.push(note.start_us);
                    compact.ends.push(rendered_end(&note));
                }
            }
            compact.cursor = end;
            if end == key.indices.len() {
                let compact = key.compact.take().unwrap();
                key.indices = compact.indices;
                key.starts = compact.starts;
                key.end_times = compact.ends;
                // Compaction reserved the old length, which the next dense frames refill: trimming
                // to 25% headroom made them regrow every few frames (~6k reallocations a dense
                // minute, 40-57 ms intake spikes on a dual-core laptop). Trim only a passage's leftovers.
                fn trim<T>(v: &mut Vec<T>) { if v.capacity() > 4 * v.len().max(1024) { v.shrink_to(2 * v.len().max(1024)); } }
                trim(&mut key.indices);
                trim(&mut key.starts);
                trim(&mut key.end_times);
                key.ends.clear();
                key.ends.extend(key.end_times.chunks(NOTE_BLOCK).map(|block| *block.iter().max().unwrap()));
                key.tree.clear();
                key.update_tree(0);
            }
        }
    }

    fn index_notes(&mut self, first: usize) {
        self.index_until(first, self.window.len());
    }

    fn index_until(&mut self, first: usize, end: usize) {
        let counts: [usize; crate::KEYS] = std::array::from_fn(|k| self.keys[k].indices.len());
        if first == 0 {
            self.max_len_us = 0;
            self.total_len_us = 0;
            self.last_visible = usize::MAX;
            let mut sizes = [0usize; crate::KEYS];
            for (_, note) in self.window.entries_range(0, end) { sizes[note.pitch as usize] += 1; }
            for (key, size) in self.keys.iter_mut().zip(sizes) {
                key.indices.reserve(size);
            }
            if end > 50_000 {
                for (i, note) in self.window.entries_range(0, end) {
                    self.keys[note.pitch as usize].indices.push(i);
                    self.max_len_us = self.max_len_us.max(note.end_us - note.start_us);
                    self.total_len_us = self.total_len_us.saturating_add(note.end_us - note.start_us);
                }
                let window = &self.window;
                self.keys.par_iter_mut().for_each(|key| {
                    let size = key.indices.len();
                    key.starts.reserve(size);
                    key.end_times.reserve(size);
                    key.ends.reserve(size.div_ceil(NOTE_BLOCK));
                    for p in 0..size { key.push_time(&window[key.indices[p]]); }
                    key.update_tree(0);
                });
                self.indexed = end;
                return;
            }
        }
        if end - first > 20_000 {
            // A dense passage: bucket the new notes by key, then each key takes its own.
            let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); crate::KEYS];
            for (i, note) in self.window.entries_range(first, end) {
                buckets[note.pitch as usize].push(i);
                self.max_len_us = self.max_len_us.max(note.end_us - note.start_us);
                self.total_len_us = self.total_len_us.saturating_add(note.end_us - note.start_us);
            }
            let window = &self.window;
            self.keys.par_iter_mut().zip(buckets.par_iter()).zip(counts.par_iter()).for_each(|((key, new), &count)| {
                for &i in new { key.push(i, &window[i]); }
                key.update_tree(count);
            });
            self.indexed = end;
            return;
        }
        for (i, note) in self.window.entries_range(first, end) {
            self.keys[note.pitch as usize].push(i, note);
            self.max_len_us = self.max_len_us.max(note.end_us - note.start_us);
            self.total_len_us = self.total_len_us.saturating_add(note.end_us - note.start_us);
        }
        for (key, count) in self.keys.iter_mut().zip(counts) { key.update_tree(count); }
        self.indexed = end;
    }

    /// `p`: rows at the perspective view's times (see `row_times`); `Perspective::OFF` = even rows.
    fn select_pixels(&mut self, now_us: u64, window_end: u64, height_time: f32, height_px: u32, p: Perspective) {
        let t0 = Instant::now();
        self.selected.clear();
        if !self.dense(height_time, height_px) {
            self.row_counts = [0; 2];
            self.selected.extend(self.window.entries()
                .filter(|(_, n)| n.start_us < window_end && n.end_us + NOTE_HOLD_MICROS > now_us)
                .map(|(i, _)| i));
            self.last_visible = self.selected.len();
            return;
        }
        // The bitmap stays zeroed between frames (extraction clears what it reads) and a
        // summary bit per word means a frame visits only touched words, not every ID
        // ever entered, which grew with the length of the song.
        let base = self.window.live_base();
        let mut bits = std::mem::take(&mut self.selected_bits);
        let mut summary = std::mem::take(&mut self.selected_summary);
        bits.resize_with(self.window.len().div_ceil(64) - base / 64, AtomicU64::default);
        summary.resize_with(bits.len().div_ceil(64), AtomicU64::default);
        // An ID below `base` would be an expired note; never index out of range for it.
        // Most marks repeat (a note spans many rows, and keys share words): a plain load skips
        // them, and only the bit that makes a word non-zero sets its summary bit. Atomic writes
        // to shared words cost ~8 ms a frame on a dual-core Ivy Bridge (HD 4000 laptop).
        let mark = |bits: &[AtomicU64], summary: &[AtomicU64], i: usize| if i >= base {
            let word = (i - base) / 64;
            let bit = 1u64 << (i % 64);
            if bits[word].load(Ordering::Relaxed) & bit != 0 { return; }
            if bits[word].fetch_or(bit, Ordering::Relaxed) == 0 {
                summary[word / 64].fetch_or(1 << (word % 64), Ordering::Relaxed);
            }
        };
        let times = row_times(now_us, height_time, height_px, p);
        // The widest row's time span (all rows are even without perspective; the top is widest with it).
        let px_us = if p.is_on() && times.len() > 1 { (times[times.len() - 1] - times[times.len() - 2]) as f64 }
            else { height_time as f64 * 1e6 / height_px.max(1) as f64 };
        // Include uncertain edge samples as well: float rounding and the GPU's
        // subpixel raster grid must never hide an exposed colour/border pixel.
        // Rounded up to a multiple of 16: rows are cached per guard, and a guard that crept
        // up by one as max_len_us grew used to throw away every cached row (~40 ms).
        let guard = (2 + (((height_time as f64 * 1e6) as u64).saturating_add(self.max_len_us) >> 21)
            + (px_us / 256.0).ceil() as u64).next_multiple_of(16);
        let height = height_px.max(1) as usize;
        let grid = if p.is_on() { RowGrid::EXACT } else { RowGrid { px: px_us, mode: self.row_mode } };
        // Keys are independent: each queries its own rows and sets bits atomically.
        let window = &self.window;
        let counts: Vec<[usize; 2]> = self.keys.par_iter_mut().map(|key| {
            let mut counts = [0usize; 2];
            if key.indices.is_empty() { return counts; }
            let last = *key.indices.last().unwrap();
            if window.get(last).is_some_and(|n| { let sure = grid.extent(n)[1]; sure[0] <= now_us && sure[1] >= window_end.saturating_add(guard) }) {
                mark(&bits, &summary, last);
                key.rows.clear();
                return counts; // top note covers the whole viewport, including its borders
            }
            let view = (height_time.to_bits() | grid.mode << 30, guard, (p.far.to_bits() as u64) << 32 | p.near.to_bits() as u64);
            let mut rows = std::mem::take(&mut key.rows);
            // Uneven perspective rows can't be shifted by whole rows as time passes: rebuilt each frame.
            if rows.len() != height || key.row_view != view || now_us < key.row_time || p.is_on() {
                rows.clear();
                rows.resize_with(height, RowNotes::default);
                key.row_head = 0;
            } else {
                let shift = ((now_us - key.row_time) as f64 / px_us).round() as usize;
                if shift >= height {
                    for row in &mut rows { row.hi = 0; }
                    key.row_head = 0;
                } else {
                    key.row_head += shift;
                    if key.row_head >= height { key.row_head -= height; }
                }
            }
            let (first, last) = rows.split_at_mut(key.row_head);
            // Notes added since the last frame end every cached answer from their start on.
            let added = key.added_start.saturating_sub(guard);
            for (row, cached) in last.iter_mut().chain(first).enumerate() {
                let time = times[row];
                if cached.hi > added { cached.hi = added; } // no store when nothing changes: the rows stay clean in cache
                if cached.lo <= time && time < cached.hi && now_us < cached.expiry {
                    counts[0] += 1;
                } else {
                    key.query_row(window, now_us, window_end, time, guard, grid, cached);
                    counts[1] += 1;
                }
                if cached.first != usize::MAX { mark(&bits, &summary, cached.first); }
                if cached.second != usize::MAX { mark(&bits, &summary, cached.second); }
                for &i in &cached.rest { mark(&bits, &summary, i); }
            }
            key.rows = rows;
            key.row_time = now_us;
            key.row_view = view;
            key.added_start = u64::MAX;
            counts
        }).collect();
        self.row_counts = counts.iter().fold([0; 2], |a, c| [a[0] + c[0], a[1] + c[1]]);
        self.build_profile[1] = t0.elapsed();
        let t0 = Instant::now();
        // The bitset deduplicates row winners and emits them in the original draw
        // order without sorting or walking every NoteSegment again.
        for (group, summary_word) in summary.iter_mut().enumerate() {
            let mut summary_bits = std::mem::take(summary_word.get_mut());
            while summary_bits != 0 {
                let block = group * 64 + summary_bits.trailing_zeros() as usize;
                summary_bits &= summary_bits - 1;
                let mut word = std::mem::take(bits[block].get_mut());
                while word != 0 {
                    self.selected.push(base + block * 64 + word.trailing_zeros() as usize);
                    word &= word - 1;
                }
            }
        }
        self.selected_bits = bits;
        self.selected_summary = summary;
        self.build_profile[2] = t0.elapsed();
    }

    fn dense(&self, height_time: f32, height_px: u32) -> bool {
        let key_count = self.keys.iter().filter(|key| !key.indices.is_empty()).count();
        // Query rows when notes compete for them, or long spans cause heavy
        // overdraw. An isolated long note must not slow a sparse window down.
        let overlap = ((height_time as f64 * 1e6) as u64).saturating_mul(key_count as u64)
            .saturating_mul(height_px.max(1) as u64) / 4;
        // The row step costs about a query per key and row, so it only pays when more notes than
        // that are on screen. `live` and the length total also count ended notes that a long note's
        // page still holds: at a song's end ~40 visible notes switched it on, cold (3 frames of 40-75 ms).
        // Once on it stays on while the rest holds, since its own output isn't the visible count.
        self.indexed == self.window.len() && self.window.live > 4096 && self.last_visible >= height_px as usize * key_count
            && (self.window.live > height_px as usize * key_count * 2 || self.total_len_us > overlap)
    }
}

enum BenchMsg {
    Step(usize, String),
    Done(benchmark::Report),
}

/// A benchmark running on a worker thread, or its result.
struct BenchRun {
    rx: Receiver<BenchMsg>,
    step: usize,
    name: String,
    report: Option<benchmark::Report>,
    started: Instant,
}

/// "Diagnose MIDI" running on a worker thread, or its result.
struct DiagRun {
    name: String,
    rx: Receiver<Result<diagnose::Report, String>>,
    progress: Arc<parser::Progress>,
    report: Option<Result<diagnose::Report, String>>,
    started: Instant,
}

/// A file being loaded on a worker thread.
struct Loading {
    name: String,
    path: String,
    rx: Receiver<Result<Arc<SongData>, String>>,
    /// Bytes parsed so far, out of `total`.
    progress: Arc<parser::Progress>,
    total: u64,
    started: Instant,
}

/// A search for the songs of a folder. Dropping it stops its thread.
struct Looking {
    rx: Receiver<Vec<queue::Song>>,
    stop: Arc<AtomicBool>,
    /// Add them to the queue rather than replace it.
    add: bool,
}

impl Drop for Looking {
    fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); }
}

/// Whether `t` says that `song` has just played to its end.
fn has_ended(was_playing: bool, t: &PlayerTelemetry, song: &SongData) -> bool {
    was_playing && !t.is_playing && t.midi_path == song.path && t.duration_us > 0 && t.playback_time_us >= t.duration_us
}

struct AppState {
    telemetry_rx: Receiver<PlayerTelemetry>,
    cmd_tx: Sender<PlayerCommand>,
    stop: Arc<AtomicBool>,
    clock: Arc<PlaybackClock>,
    last_telemetry: PlayerTelemetry,
    current_song: Option<VisualSong>,
    /// The look last pushed to egui and the song; `None` forces a re-apply.
    applied_look: Option<(theme::UiTheme, theme::NotePalette, Vec<[u8; 3]>, usize)>,
    playback_time_us: u64,
    slider_override_us: Option<u64>,
    /// Everything saved between runs (see `settings`).
    cfg: Settings,
    /// MIDI outputs (choice, display name) and the selected one.
    outputs: Vec<(output::OutputChoice, String)>,
    output_idx: usize,
    /// Playback speed multiplier.
    tempo: f64,
    log_stats: bool,
    /// The benchmark window (see `benchmark`).
    benchmark: Option<BenchRun>,
    diagnose: Option<DiagRun>,
    loading: Option<Loading>,
    queue: queue::Queue,
    /// The queue's song that `loading` loads.
    loading_id: Option<u64>,
    /// When the next song loads after one that couldn't be opened, in egui's time.
    skip_at: Option<f64>,
    /// The song has played to its end, and only what loads kept the next one from following.
    over: bool,
    looking: Vec<Looking>,
    /// Playing an FL project's opening while the whole song loads (see
    /// `Settings::flp_quick_start`): where that opening ends, and whether playback was
    /// paused there to wait.
    quick: Option<(u64, bool)>,
    /// An archive holding several MIDIs, and its (name, size) entries, while the user picks one.
    choosing: Option<(std::path::PathBuf, Vec<(String, u64)>)>,
    panel: chrome::Panel,
    queue_view: queue_ui::View,
    watch: watch::Watch,
    /// Where the notes were drawn last.
    #[cfg(test)]
    notes: egui::Rect,
    settings_tab: settings_ui::SettingsTab,
    settings_search: String,
    visible: VisibleNotes,
    strips: strip::Strips,
    /// The parallax view's layers (empty in the other views).
    parallax: parallax::Parallax,
    matrix: matrix::Matrix,
    glow: glow::Glow,
    confetti: confetti::Confetti,
    /// Reused across frames; the GPU callback holds a clone until it renders.
    instances: Arc<gpu::InstanceRing>,
    /// Display refresh rate reported by the compositor (for the VSync label).
    refresh_rate_hz: Option<f32>,
    /// The last load error, shown until dismissed or a new load starts.
    message: Option<chrome::Message>,
    fps: f32,
    last_frame: Option<Instant>,
    /// When the previous `update` returned (see `FrameTimes::outside`).
    last_update_end: Option<Instant>,
    seek_script: Vec<(Duration, u64)>,
    script_start: Option<Instant>,
    #[allow(dead_code)]
    timer_guard: TimerGuard,
    updater: update::Updater,
    frame_times: FrameTimes,
    frame_log: Option<FrameLog>,
    /// Where to seek once the file given on the command line has loaded.
    open_at_us: Option<u64>,
    export: export_ui::ExportUi,
}

impl AppState {
    fn new(cfg: Settings, outputs: Vec<(output::OutputChoice, String)>, output_idx: usize, telemetry_rx: Receiver<PlayerTelemetry>,
        cmd_tx: Sender<PlayerCommand>, stop: Arc<AtomicBool>, clock: Arc<PlaybackClock>) -> Self
    {
        let timer_guard = create_timer_guard();
        Self {
            telemetry_rx,
            cmd_tx,
            stop,
            clock,
            last_telemetry: PlayerTelemetry::default(),
            current_song: None,
            applied_look: None,
            playback_time_us: 0,
            slider_override_us: None,
            outputs,
            output_idx,
            tempo: 1.0,
            log_stats: false,
            benchmark: None,
            diagnose: None,
            loading: None,
            queue: Default::default(),
            loading_id: None,
            skip_at: None,
            over: false,
            looking: Vec::new(),
            quick: None,
            choosing: None,
            panel: Default::default(),
            queue_view: Default::default(),
            watch: Default::default(),
            #[cfg(test)]
            notes: egui::Rect::NOTHING,
            settings_tab: settings_ui::SettingsTab::Look,
            settings_search: String::new(),
            visible: VisibleNotes::default(),
            strips: Default::default(),
            parallax: parallax::Parallax::default(),
            matrix: matrix::Matrix::new(),
            glow: glow::Glow::default(),
            confetti: confetti::Confetti::default(),
            instances: Arc::default(),
            refresh_rate_hz: vsync::refresh_hz(),
            message: None,
            fps: 0.0,
            last_frame: None,
            last_update_end: None,
            // Debug: `KIM_SEEK_SCRIPT=10=9:00,20=3:00` seeks to 9:00 ten seconds after the song opens, and so on.
            seek_script: std::env::var("KIM_SEEK_SCRIPT").ok().map(|s| s.split(',').filter_map(|e| {
                let (at, to) = e.split_once('=')?;
                Some((Duration::from_secs_f64(at.parse().ok()?), bench::parse_time(to).ok()?))
            }).collect()).unwrap_or_default(),
            script_start: None,
            timer_guard,
            updater: update::Updater::new(cfg.check_updates, cfg.last_update_check),
            cfg,
            frame_times: FrameTimes::default(),
            frame_log: FrameLog::from_env(),
            open_at_us: None,
            export: Default::default(),
        }
    }
}

impl eframe::App for AppState {
    /// The note area's colour, so it needs no fill of its own (see `ui::draw_piano_roll`).
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] { Color32::from_rgb(20, 20, 24).to_normalized_gamma_f32() }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Before the frame limiter's sleep, so that sleep is not counted as time outside.
        let outside = self.last_update_end.map_or(Duration::ZERO, |end| end.elapsed());
        let entered = Instant::now();
        if self.current_song.is_some() && !self.seek_script.is_empty() {
            let start = *self.script_start.get_or_insert_with(Instant::now);
            if start.elapsed() >= self.seek_script[0].0 {
                let (_, target) = self.seek_script.remove(0);
                self.seek(target);
            }
        }
        match self.updater.poll() {
            update::Outcome::Restart => {
                self.save_settings();
                update::relaunch();
            }
            update::Outcome::Checked => self.save_settings(),
            update::Outcome::Nothing => {}
        }
        if self.cfg.fps_limit > 0 {
            if let Some(prev) = self.last_frame {
                let target = prev + std::time::Duration::from_secs_f64(1.0 / self.cfg.fps_limit as f64);
                if let Some(left) = target.checked_duration_since(Instant::now()) {
                    // Sleep is coarse; spin the last stretch.
                    std::thread::sleep(left.saturating_sub(std::time::Duration::from_micros(1500)));
                    while Instant::now() < target {
                        std::hint::spin_loop();
                    }
                }
            }
        }

        let frame_start = Instant::now();
        self.frame_times.limiter = frame_start - entered;
        if let Some(prev) = self.last_frame {
            self.frame_times.interval = frame_start - prev;
            let dt = (frame_start - prev).as_secs_f32();
            if dt > 0.0 {
                let instantaneous = 1.0 / dt;
                self.fps = 0.85 * self.fps + 0.15 * instantaneous;
            }
        }
        self.last_frame = Some(frame_start);

        let now = ctx.input(|i| i.time);
        self.poll_loading(now);
        self.poll_queue(now);

        let mut ended = false;
        while let Ok(mut t) = self.telemetry_rx.try_recv() {
            let duration_cap = t.duration_us.max(1);
            ended |= self.current_song.as_ref().is_some_and(|s| has_ended(self.last_telemetry.is_playing, &t, &s.data));
            let mut new_time = if t.is_playing {
                self.clock.now_us()
            } else {
                t.playback_time_us
            };
            new_time = new_time.min(duration_cap);
            self.playback_time_us = new_time;
            t.playback_time_us = new_time;
            self.last_telemetry = t;
        }
        if ended { self.song_ended(); }
        // An FL project's opening ends before the rest has loaded: wait there.
        if let Some((wait_us, auto_paused)) = &mut self.quick {
            if self.last_telemetry.is_playing && self.playback_time_us >= *wait_us {
                *auto_paused = true;
                let at = *wait_us;
                self.toggle_play(at);
            }
        }

        let duration_us = self
            .current_song
            .as_ref()
            .map(|s| s.data.tempo.duration_us())
            .unwrap_or(self.last_telemetry.duration_us)
            .max(1);

        let mut current_time_us = if let Some(override_us) = self.slider_override_us {
            override_us
        } else if self.last_telemetry.is_playing {
            self.clock.now_us()
        } else {
            self.playback_time_us
        };
        current_time_us = current_time_us.min(duration_us);

        let bars = self.watch_frame(ctx);

        // Consumed before the widgets run, so a focused button doesn't also react to it.
        if self.current_song.is_some()
            && !ctx.wants_keyboard_input()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Space))
        {
            self.toggle_play(current_time_us);
        }

        if !ctx.wants_keyboard_input() {
            let (open, previous, next, back, fwd) = ctx.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::COMMAND, egui::Key::O),
                    i.consume_key(egui::Modifiers::COMMAND, egui::Key::ArrowLeft),
                    i.consume_key(egui::Modifiers::COMMAND, egui::Key::ArrowRight),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight),
                )
            });
            if open {
                self.open_file(false);
            }
            if previous { self.previous_song(current_time_us); }
            if next { self.next_song(); }
            // (else Esc is for an open dialog or menu)
            if (self.loading.is_some() || !self.looking.is_empty()) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                self.cancel_loading();
            }
            if self.current_song.is_some() && (back || fwd) {
                let target = if fwd { current_time_us.saturating_add(chrome::SEEK_STEP_US) } else { current_time_us.saturating_sub(chrome::SEEK_STEP_US) };
                self.seek(target.min(duration_us));
            }
        }

        // (all that were dropped together come in one frame)
        let dropped: Vec<_> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        // (where they were let go isn't known, so it can't matter)
        let adds = self.panel == chrome::Panel::Queue;
        if !dropped.is_empty() { self.open_paths(dropped, adds); }
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            chrome::drop_hint(ctx, if adds { "Drop to add to the queue" } else { "Drop to play" });
        }

        self.updater.window(ctx);
        self.choose_entry(ctx);

        if bars {
            self.top_bar(ctx, current_time_us);
            self.seek_bar(ctx, &mut current_time_us, duration_us);
        }
        self.panels(ctx);

        let look = (self.cfg.ui_theme, self.cfg.note_palette, self.cfg.custom_colors.clone(), self.cfg.rainbow_size);
        if self.applied_look.as_ref() != Some(&look) {
            if self.applied_look.as_ref().map(|l| l.0) != Some(look.0) {
                look.0.apply(ctx);
            }
            if let Some(song) = &mut self.current_song {
                song.set_palette(look.1, &look.2, look.3);
                self.visible.instance_ring_id = u64::MAX; // drops the cached note colors
                self.parallax.clear();
            }
            self.applied_look = Some(look);
        }
        self.visible.set_collapse(self.cfg.collapse_overlaps);
        self.visible.row_mode = self.cfg.row_mode();
        self.visible.set_max_instances(self.cfg.max_instances);
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ctx, |ui| {
                let notes = draw_piano_roll(
                    ui,
                    frame,
                    self.current_song.as_ref(),
                    current_time_us,
                    duration_us,
                    self.cfg.note_speed,
                    self.cfg.notes_rise,
                    self.cfg.note_mode(),
                    self.cfg.piano_layout,
                    (self.cfg.view, self.cfg.keyboard_side, self.cfg.parallax_far, self.cfg.horizontal_keyboard, self.cfg.perspective_far, self.cfg.matrix_fade),
                    &mut self.visible,
                    &mut self.strips,
                    &mut self.parallax,
                    &mut self.matrix,
                    (&mut self.glow, self.cfg.glow_look()),
                    (&mut self.confetti, self.cfg.confetti_look()),
                    &mut self.instances,
                    &mut self.frame_times,
                );
                let now = stats::Now { t: &self.last_telemetry, now_us: current_time_us, duration_us, fps: self.fps,
                    output: self.outputs.get(self.output_idx).map_or("No synth", |o| &o.1) };
                if self.current_song.is_some() { stats::show(ui, notes, &now, &mut self.cfg.stats, self.cfg.synth_stats); }
                self.over_notes(ui, notes);
                #[cfg(test)]
                { self.notes = notes; }
            });

        self.export.window(ctx);
        self.benchmark_window(ctx);
        self.diagnose_window(ctx);
        if !self.watch.on { chrome::resize_edges(ctx); }
        self.watch_end(ctx);

        if let Some(log) = &mut self.frame_log {
            let t = &mut self.frame_times;
            (t.outside, t.prepare, t.paint, t.upload) = (outside, gpu::take_prepare(), gpu::take_paint(), gpu::take_upload());
            t.svms = self.last_telemetry.svms.as_ref().map_or((0, 0.0), |s| (s.over_budget, s.load_max));
            log.record(frame_start.elapsed(), t);
        }

        // Always keep egui's animation loop active.
        ctx.request_repaint();
        self.last_update_end = Some(Instant::now());
    }

    fn on_exit(&mut self) {
        self.save_settings();
        let _ = self.cmd_tx.send(PlayerCommand::Stop);
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl AppState {
    fn reset_visible_indices(&mut self) {
        drop_song_views(&mut self.visible, &mut self.parallax);
        self.strips.clear();
    }

    /// Jump to `target_us`, keeping the clock running or paused as it was.
    fn seek(&mut self, target_us: u64) {
        let _ = self.cmd_tx.send(PlayerCommand::Seek(target_us));
        self.over = false;
        self.playback_time_us = target_us;
        if self.last_telemetry.is_playing {
            self.clock.set_running(target_us);
        } else {
            self.clock.set_paused(target_us);
        }
    }

    /// Stop playing, silence every note and go back to the start; the song stays loaded.
    fn stop(&mut self) {
        let _ = self.cmd_tx.send(PlayerCommand::Halt);
        self.over = false;
        self.last_telemetry.is_playing = false;
        self.playback_time_us = 0;
        self.slider_override_us = None;
        self.clock.set_paused(0);
    }

    fn toggle_play(&mut self, current_time_us: u64) {
        self.playback_time_us = current_time_us;
        if self.last_telemetry.is_playing {
            let _ = self.cmd_tx.send(PlayerCommand::Pause);
            self.last_telemetry.is_playing = false;
            self.clock.set_paused(current_time_us);
        } else {
            let _ = self.cmd_tx.send(PlayerCommand::Resume);
            self.over = false;
            self.last_telemetry.is_playing = true;
            self.clock.set_running(current_time_us);
        }
    }

    /// Remember settings between runs.
    fn save_settings(&self) {
        let mut cfg = self.cfg.clone();
        cfg.output = self.outputs.get(self.output_idx).map_or_else(String::new, |o| o.1.clone());
        cfg.check_updates = self.updater.enabled;
        cfg.last_update_check = self.updater.last_check;
        cfg.save();
    }

    /// Asks for files and plays them, or adds them to the queue.
    fn open_file(&mut self, add: bool) {
        let Some(paths) = rfd::FileDialog::new()
            .add_filter("MIDI file or archive", &archive::EXTENSIONS)
            .add_filter("All files", &["*"])
            .pick_files()
        else {
            return;
        };
        self.open_paths(paths, add);
    }

    /// Stop the load in progress, if any: its worker fails at its next read.
    fn drop_load(&mut self) {
        self.loading_id = None;
        if let Some(l) = self.loading.take() {
            l.progress.cancel();
        }
        self.release_opening();
    }

    /// The rest of an FL project won't come: its opening plays on, should it have been waiting.
    fn release_opening(&mut self) {
        let waited = matches!(self.quick.take(), Some((_, true)));
        if waited && !self.last_telemetry.is_playing { self.toggle_play(self.playback_time_us); }
    }

    /// Stop what the notice over the notes shows: the load or, without one, the searches.
    fn cancel_loading(&mut self) {
        if self.loading.is_some() { self.drop_load() } else { self.looking.clear() }
    }

    /// Play these files and the songs of these folders instead of the queue, or `add` them to it. An archive holding
    /// several MIDIs asks which one if it is all there is to open.
    fn open_paths(&mut self, paths: Vec<std::path::PathBuf>, add: bool) {
        if !add {
            self.looking.clear();
            self.skip_at = None;
            self.choosing = None;
            if let [path] = &paths[..] {
                let list = archive::choices(path);
                if !list.is_empty() {
                    self.choosing = Some((path.clone(), list));
                    return;
                }
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        // (what is added while a folder is searched comes after it)
        if self.looking.is_empty() && !paths.iter().any(|p| p.is_dir()) {
            return self.enqueue(queue::collect(paths, &stop), add);
        }
        // (a folder on a slow drive can take a while)
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.looking.push(Looking { rx, stop: stop.clone(), add });
        std::thread::spawn(move || { let _ = tx.send(queue::collect(paths, &stop)); });
    }

    fn enqueue(&mut self, songs: Vec<queue::Song>, add: bool) {
        if songs.is_empty() {
            self.message = Some(chrome::Message { text: "No MIDI files in that folder.".into(), damaged: false });
        } else if add {
            let first = self.queue.add(songs);
            if self.current_song.is_none() && self.loading.is_none() && self.skip_at.is_none() {
                if let Some(id) = first { self.play_song(id); }
            }
        } else {
            self.queue.replace(songs);
            if let Some(id) = self.queue.next() { self.play_song(id); }
        }
    }

    /// Load a song of the queue and play it; what plays goes on until then.
    fn play_song(&mut self, id: u64) {
        let Some(song) = self.queue.get(id) else { return };
        let (path, entry) = (song.path.clone(), song.entry.clone());
        self.queue.aim(id);
        self.skip_at = None;
        self.load_entry(path, entry);
        self.loading_id = Some(id);
    }

    /// Next and Previous, counted from the song that loads if one does. Back to what plays, only that load ends (unless
    /// just an FL project's opening of it is there).
    fn go_to(&mut self, id: u64) {
        if self.queue.current().is_some_and(|i| self.queue.songs()[i].id == id && self.queue.songs()[i].facts.is_some()) { self.drop_load() } else { self.play_song(id) }
    }

    fn next_song(&mut self) {
        let next = match self.loading_id { Some(id) => self.queue.after(id), None => self.queue.next() };
        if let Some(id) = next { self.go_to(id); }
    }

    fn previous_song(&mut self, now_us: u64) {
        let before = match self.loading_id {
            Some(id) => self.queue.before(id),
            None => self.queue.previous().filter(|_| self.current_song.is_none() || now_us <= RESTART_US),
        };
        match before {
            Some(id) => self.go_to(id),
            None if self.current_song.is_some() && self.loading_id.is_none() => self.seek(0),
            None => {}
        }
    }

    fn song_ended(&mut self) {
        self.over = true;
        self.go_on();
    }

    /// On to the next song, if there is one and none loads already.
    fn go_on(&mut self) {
        let Some(id) = self.queue.next().filter(|_| self.loading.is_none()) else { return };
        if self.over {
            self.queue.ended();
            self.unload(); // (first: two songs would take twice the memory)
        }
        self.play_song(id);
    }

    /// Songs were removed from the queue: if the one that loads was, that ends, and the next has its turn.
    fn forget_removed(&mut self) {
        // (the rest of an FL project that plays is still wanted, as a song that plays is)
        if self.quick.is_some() || self.loading_id.is_none_or(|id| self.queue.get(id).is_some()) { return; }
        self.drop_load();
        if self.current_song.is_none() || self.over { self.go_on(); }
    }

    /// Folder searches that are done, and the end of the wait after a song that couldn't be opened.
    fn poll_queue(&mut self, now: f64) {
        // (one after the other, as they were opened)
        while let Some(first) = self.looking.first() {
            let songs = match first.rx.try_recv() {
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                songs => songs.unwrap_or_default(),
            };
            let add = self.looking.remove(0).add;
            self.enqueue(songs, add);
        }
        if self.skip_at.is_some_and(|t| now >= t) {
            self.skip_at = None;
            self.go_on();
        }
    }

    /// No song, and none on its way.
    fn idle(&self) -> bool { self.current_song.is_none() && self.loading.is_none() && self.skip_at.is_none() && self.looking.is_empty() }

    /// The archive picker: one row per MIDI in the archive, click to load it.
    fn choose_entry(&mut self, ctx: &egui::Context) {
        let Some((path, list)) = &self.choosing else { return };
        let mut chosen = None;
        let title = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let (open, _) = widgets::dialog(ctx, &format!("Open from {title}"), 520.0, |ui| {
            ui.label(format!("{} MIDI files in this archive. Pick one:", list.len()));
            ui.add_space(6.0);
            ui.spacing_mut().item_spacing.y = 0.0;
            // (only the rows in sight: an archive can hold thousands)
            egui::ScrollArea::vertical().id_salt("entries").max_height(400.0).show_rows(ui, widgets::HEIGHT, list.len(), |ui, rows| for i in rows {
                let (name, size) = &list[i];
                // ponytail: ~6 bytes per note (on + off with running status) in a
                // plain MIDI; wrong for compressed entries, so those get none.
                let plain = [".mid", ".midi", ".smf", ".kar"].iter().any(|e| name.to_ascii_lowercase().ends_with(e));
                let notes = if plain { format!(" · ~{} notes", si(*size as f64 / 6.0)) } else { String::new() };
                if widgets::entry(ui, name, &format!("{}{notes}", ui::bytes(*size as f64))).clicked() { chosen = Some(i); }
            });
        });
        if let Some(i) = chosen {
            let (path, mut list) = self.choosing.take().unwrap();
            self.enqueue(vec![queue::Song::new(path, Some(list.swap_remove(i).0))], false);
        } else if !open {
            self.choosing = None;
        }
    }

    /// Load `path` (and the file `entry` inside it, if an archive) on a worker thread;
    /// `poll_loading` picks up the result.
    fn load_entry(&mut self, path: std::path::PathBuf, entry: Option<String>) {
        let mut name = path
            .file_name()
            .map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
        if let Some(e) = &entry {
            name = format!("{name} › {e}");
        }
        let total = std::fs::metadata(&path).map_or(1, |m| m.len());
        self.drop_load();
        let progress = Arc::new(parser::Progress::default());
        progress.verify_all.store(self.cfg.verify_repeats, std::sync::atomic::Ordering::Relaxed);
        progress.quick_flp.store(self.cfg.flp_quick_start, std::sync::atomic::Ordering::Relaxed);
        *progress.entry.lock().unwrap() = entry;
        self.quick = None;
        let song_path = path.to_string_lossy().into_owned();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (vel_levels, p) = (self.cfg.velocity_levels, progress.clone());
        std::thread::spawn(move || {
            let _ = tx.send(SongData::load(&path, vel_levels, &p).map_err(|e| e.to_string()));
        });
        self.message = None;
        self.loading = Some(Loading {
            name,
            path: song_path,
            rx,
            progress,
            total,
            started: Instant::now(),
        });
    }

    fn poll_loading(&mut self, now: f64) {
        let Some(l) = &self.loading else { return };
        let early = l.progress.early.lock().ok().and_then(|mut e| e.take());
        if let Some((midi, cut)) = early {
            let song = SongData::from_midi(l.path.clone(), midi, l.started.elapsed());
            let wait_us = song.tempo.tick_to_time_with_cache(cut, &mut Default::default());
            self.start_song(song);
            if let Some(id) = self.loading_id { self.queue.started(id); }
            self.quick = Some((wait_us, false));
            return;
        }
        let Some(l) = &self.loading else { return };
        let result = match l.rx.try_recv() {
            Ok(result) => result,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => Err("loader thread died".into()),
        };
        let name = self.loading.take().map(|l| l.name).unwrap_or_default();
        let quick = self.quick.take();
        let id = self.loading_id.take();
        if let (Some(id), Ok(song)) = (id, &result) {
            self.queue.started(id);
            self.queue.learn(id, song.midi.note_count as u64, song.tempo.duration_us());
        }
        match result {
            Ok(song) => match quick {
                // The whole song replaces its opening at the same place, playing or not.
                Some((_, auto_paused)) => {
                    let (at, playing) = (self.playback_time_us, self.last_telemetry.is_playing || auto_paused);
                    self.start_song(song);
                    if at > 0 {
                        self.seek(at);
                    }
                    if !playing {
                        self.toggle_play(at);
                    }
                }
                None => self.start_song(song),
            },
            Err(e) => {
                self.message = Some(chrome::Message { text: format!("Couldn't open {name}: {e}"), damaged: false });
                self.open_at_us = None; // (`--from` is for that song)
                if let Some(id) = id { self.queue.failed(id); }
                if quick.is_some_and(|q| q.1) && !self.last_telemetry.is_playing { self.toggle_play(self.playback_time_us); }
                if (self.queue.current().is_none() || self.over) && self.queue.next().is_some() { self.skip_at = Some(now + SKIP_AFTER); }
            }
        }
    }

    /// Start playing `song` from the beginning (or where `--from` said).
    fn start_song(&mut self, song: Arc<SongData>) {
        let duration = song.tempo.duration_us();
        let damage = song.midi.damage.as_ref()
            .map(|d| chrome::Message { text: format!("This file is damaged, playing what is there: {d}"), damaged: true });
        // Reset the clock before Play so it can't override the player's start.
        self.clock.set_paused(0);
        let _ = self.cmd_tx.send(PlayerCommand::Play(song.clone()));
        if let Some(us) = self.open_at_us.take() {
            let _ = self.cmd_tx.send(PlayerCommand::Seek(us));
        }

        self.over = false;
        self.last_telemetry.midi_path = song.path.clone();
        self.last_telemetry.duration_us = duration;
        self.last_telemetry.playback_time_us = 0;
        self.last_telemetry.is_playing = true;
        self.current_song = Some(VisualSong::new(song));
        self.applied_look = None;
        self.playback_time_us = 0;
        self.slider_override_us = None;
        self.message = damage;
        self.reset_visible_indices();
    }
}



fn generate_palette(count: usize) -> Vec<Color32> {
    const BASE_COLORS: &[Color32] = &[
        Color32::from_rgb(0xFF, 0x8C, 0x42),
        Color32::from_rgb(0x3B, 0x9C, 0xFF),
        Color32::from_rgb(0x69, 0xDB, 0x7C),
        Color32::from_rgb(0xE0, 0x6C, 0x75),
        Color32::from_rgb(0xB0, 0x7B, 0xE0),
        Color32::from_rgb(0xFF, 0xC5, 0x3D),
        Color32::from_rgb(0x4D, 0x96, 0xB5),
        Color32::from_rgb(0xFF, 0x6F, 0x91),
    ];

    if count == 0 {
        return Vec::new();
    }
    // ***CHANGED***: Force HSV generator for 16 colors, otherwise use base
    if count <= BASE_COLORS.len() && count != 16 {
        return BASE_COLORS[..count].to_vec();
    }

    let mut colors = Vec::with_capacity(count);
    let mut hue = 0.0f32;
    let step = 0.618_033_988_75; // golden ratio conjugate
    for _ in 0..count {
        hue = (hue + step) % 1.0;
        colors.push(color_from_hsv(hue, 0.6, 0.95));
    }
    colors
}

/// Shared by drawing and the renderer benchmark, so both measure the same work.
fn build_note_instances(
    song: &VisualSong,
    visible: &mut VisibleNotes,
    now_us: u64,
    window_end: u64,
    height_time: f32,
    height_px: u32,
    piano_layout: bool,
    // Rows at the perspective view's times (see `row_times`); `Perspective::OFF` = even rows.
    perspective: Perspective,
    instances: &mut Arc<gpu::InstanceRing>,
) -> ([bool; crate::KEYS], [bool; crate::KEYS], [Color32; crate::KEYS]) {
    if visible.instance_ring_id != instances.id() {
        *instances = Arc::new(gpu::InstanceRing::default());
        visible.instance_ring_id = instances.id();
        visible.retired_slots.clear();
        visible.instance_style = None;
        visible.selection.clear();
    }
    let t_retire = Instant::now();
    visible.build_profile = [Duration::ZERO; 6];
    if !visible.retired_slots.is_empty() {
        let ring = Arc::make_mut(instances);
        for slot in visible.retired_slots.drain(..) { ring.release(slot.id, slot.version); }
    }
    visible.build_profile[4] = t_retire.elapsed();
    let mut active_keys = [false; crate::KEYS];
    let mut struck = [false; crate::KEYS];
    let mut active_colors = [Color32::TRANSPARENT; crate::KEYS];
    // A key lights for a note sounding now or started since the last frame: notes shorter than a
    // frame would otherwise light it only when one happens to span a frame's instant.
    let since = visible.lit_since(now_us);
    visible.keys_lit_us = now_us;
    // Flat views draw notes on whole rows: one reaches the keyboard line once its rounded start does,
    // up to half a row before its own (see `RowGrid`).
    let lit_us = if perspective.is_on() { now_us } else { now_us + (height_time as f64 * 5e5 / height_px.max(1) as f64) as u64 };
    // A key is struck by each note that reached the line since the last frame, not by what shows again of an older one.
    let line = since + (lit_us - now_us);
    let strikes = |n: &NoteSegment| n.start_us > line && n.start_us <= lit_us && n.channel & NO_START_BORDER == 0;
    let dense = visible.dense(height_time, height_px);
    let style = (piano_layout, dense);
    if !dense {
        // Sparse windows are cheaper to visit directly than to query every row.
        let write = visible.instance_dirty || visible.instance_style != Some(style) || visible.instance_revision != visible.revision
            || visible.instance_height_time != height_time.to_bits() || now_us >= visible.instance_expiry;
        if write {
            let buf = Arc::make_mut(instances);
            buf.begin(now_us);
                let mut expiry = u64::MAX;
            let passes = if piano_layout { 2 } else { 1 };
            let indices: Vec<_> = (0..passes).flat_map(|pass| visible.window.entries().rev()
                .filter(move |(_, n)| !piano_layout || is_black_key(n.pitch) == (pass == 0)))
                .filter(|(_, n)| n.start_us < window_end && n.end_us + NOTE_HOLD_MICROS > now_us)
                .map(|(i, _)| i).collect();
            visible.last_visible = indices.len();
            for i in indices {
                let note = visible.window[i];
                let color = song.color_for(&note);
                struck[note.pitch as usize] |= strikes(&note);
                if note.start_us <= lit_us && (note.end_us > lit_us || note.start_us > since) && !active_keys[note.pitch as usize] {
                    active_keys[note.pitch as usize] = true;
                    active_colors[note.pitch as usize] = color;
                }
                expiry = expiry.min(note.end_us + NOTE_HOLD_MICROS);
                let slot = visible.instance_slots[i];
                if slot.id != u32::MAX && buf.version(slot.id) == slot.version { buf.push_slot(slot.id); continue; }
                visible.release_slot(slot);
                visible.cache_instance(i, buf, gpu::NoteInstance::new(&note, color, visible.whole_us(&note)), note.end_us + NOTE_HOLD_MICROS);
            }
            visible.instance_expiry = expiry;
        } else {
            for note in visible.window.iter().rev() {
                struck[note.pitch as usize] |= strikes(note);
                if note.start_us <= lit_us && (note.end_us > lit_us || note.start_us > since) && !active_keys[note.pitch as usize] {
                    active_keys[note.pitch as usize] = true;
                    active_colors[note.pitch as usize] = song.color_for(note);
                }
            }
        }
        visible.instance_style = Some(style);
        visible.instance_revision = visible.revision;
        visible.instance_height_time = height_time.to_bits();
        if instances.len() > visible.max_instances && visible.max_instances > 0 {
            Arc::make_mut(instances).cap(visible.max_instances, now_us, piano_layout);
        }
        visible.instance_dirty = false;
        return (active_keys, struck, active_colors);
    }
    // Keyboard state includes sounding notes too short to cover a raster sample.
    let t0 = Instant::now();
    for (pitch, key) in visible.keys.iter().enumerate() {
        let mut before = key.starts.partition_point(|&start| start <= lit_us);
        struck[pitch] = (0..before).rev().take_while(|&p| key.starts[p] > line).any(|p| visible.window.get(key.indices[p]).is_some_and(&strikes));
        // The newest note started since the last frame, however short.
        if before > 0 && key.starts[before - 1] > since {
            if let Some(note) = visible.window.get(key.indices[before - 1]) {
                active_keys[pitch] = true;
                active_colors[pitch] = song.color_for(note);
                continue;
            }
        }
        while let Some(p) = key.covering(before, lit_us) {
            let Some(note) = visible.window.get(key.indices[p]) else { before = p; continue; };
            if note.end_us > lit_us {
                active_keys[pitch] = true;
                active_colors[pitch] = song.color_for(note);
                break;
            }
            before = p;
        }
    }
    visible.build_profile[0] = t0.elapsed();
    visible.select_pixels(now_us, window_end, height_time, height_px, perspective);
    let t0 = Instant::now();
    if visible.instance_dirty || visible.instance_style != Some(style) || visible.selected != visible.selection {
        let buf = Arc::make_mut(instances);
        buf.begin(now_us);
        // Newest first; in the piano layout one pass routes naturals behind the sharps.
        let selected = std::mem::take(&mut visible.selected);
        for &i in selected.iter().rev() {
            let slot = visible.instance_slots[i];
            if piano_layout { buf.route_naturals(!is_black_key(visible.window[i].pitch)); }
            if slot.id != u32::MAX && buf.version(slot.id) == slot.version {
                buf.push_slot(slot.id);
                continue;
            }
            visible.release_slot(slot);
            let note = visible.window[i];
            let color = song.color_for(&note);
            visible.cache_instance(i, buf, gpu::NoteInstance::new(&note, color, visible.whole_us(&note)), note.end_us + NOTE_HOLD_MICROS);
        }
        buf.finish();
        visible.selected = selected;
        std::mem::swap(&mut visible.selection, &mut visible.selected);
        visible.instance_style = Some(style);
    }
    visible.instance_dirty = false;
    visible.build_profile[3] = t0.elapsed();
    let t0 = Instant::now();
    if instances.len() > visible.max_instances && visible.max_instances > 0 {
        Arc::make_mut(instances).cap(visible.max_instances, now_us, piano_layout);
    }
    visible.build_profile[5] = t0.elapsed();
    (active_keys, struck, active_colors)
}

fn color_from_hsv(h: f32, s: f32, v: f32) -> Color32 {
    let i = (h * 6.0).floor() as i32;
    let f = h * 6.0 - i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - f * s);
    let t = v * (1.0 - (1.0 - f) * s);

    let (r, g, b) = match i.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };

    Color32::from_rgb((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn piano_columns_follow_the_keys() {
        let c = key_columns(true, 21, 108); // a full 88-key piano: 52 white keys
        let white = 1.0 / 52.0;
        assert_eq!(c[21], (0.0, white)); // A0
        assert!((c[108].1 - 1.0).abs() < 1e-5); // C8 ends at the right edge
        // white keys tile
        let whites: Vec<_> = (21..=108u8).filter(|&p| !is_black_key(p)).collect();
        for w in whites.windows(2) {
            assert!((c[w[0] as usize].1 - c[w[1] as usize].0).abs() < 1e-5);
        }
        // C#4 sits over the line between C4 and D4, nudged left; D#4 nudged right; G#4 centred
        let line = |lower: u8| c[lower as usize].1;
        let centre = |p: u8| (c[p as usize].0 + c[p as usize].1) / 2.0;
        assert!(centre(61) < line(60) && line(60) - centre(61) < white / 2.0);
        assert!(centre(63) > line(62));
        assert!((centre(68) - line(67)).abs() < 1e-5);
        // a sharp is 0.65 of a white key wide and overlaps both neighbours
        assert!(((c[61].1 - c[61].0) / white - 0.65).abs() < 1e-4);
        assert!(c[61].0 < c[60].1 && c[61].1 > c[62].0);
        // a range that starts and ends on sharps gets room for them (A#, nudged right,
        // pokes out a little at the far end, as it does in Piano From Above)
        let c = key_columns(true, 22, 106);
        assert!(c[22].0 >= 0.0 && c[106].1 <= 1.01);
        // even: a column per semitone
        let c = key_columns(false, 60, 71);
        assert_eq!(c[60], (0.0, 1.0 / 12.0));
        assert!((c[71].1 - 1.0).abs() < 1e-6);
    }

    #[test]
    fn row_snapping_keeps_order_rows_and_chunks() {
        let g = RowGrid { px: 777.777_777_8, mode: 1 };
        let n = |start_us, end_us| NoteSegment { source: 0, start_us, end_us, track: 0, channel: 0, pitch: 60 };
        let row = |t: u64| (t as f64 / g.px - 0.5).ceil();
        let mut last = 0;
        for s in (1_000_000..1_010_000).step_by(37) {
            let m = g.snap(&n(s, s + 50)).unwrap();
            assert!(m.start_us >= last, "order kept");
            last = m.start_us;
            assert_eq!(row(m.start_us), row(s), "rounds back to its row");
            assert_eq!(row(m.end_us), row(s) + 1.0, "a whole note keeps one row");
        }
        // Everything decoded before a chunk split snaps before it, everything after it after.
        let h = g.split(1_005_000, 1_000_000);
        assert!(h <= 1_005_000 && h > 1_000_000);
        assert!(g.snap(&n(h - 1, h)).unwrap().start_us < h && g.snap(&n(h, h + 1)).unwrap().start_us > h);
        assert!(RowGrid { mode: 2, ..g }.snap(&n(0, 300)).is_none(), "exact: under half a row is not drawn");
    }

    #[test]
    fn exact_culling_only_drops_what_is_hidden() {
        let n = |start_us, end_us| NoteSegment { source: 0, start_us, end_us, track: 0, channel: 0, pitch: 60 };
        let mut prev = n(100, 500);
        assert!(!n(101, 500).absorb(&mut prev)); // starts a µs later: prev shows above it
        assert!(!n(100, 499).absorb(&mut prev)); // ends sooner: prev shows below it
        assert!(n(100, 500).absorb(&mut prev)); // same span: hidden
        assert!(n(100, 800).absorb(&mut prev)); // same start, longer: hidden
        assert_eq!((prev.start_us, prev.end_us), (100, 800));
    }

    #[test]
    fn culls_only_fully_hidden_notes() {
        let n = |start_us, end_us, pitch| NoteSegment { source: 0, start_us, end_us, track: 0, channel: 0, pitch };
        let mut out = vec![];
        let mut last = [usize::MAX; crate::KEYS];
        push_culled(&mut out, &mut last, 0, n(0, 500, 60));
        push_culled(&mut out, &mut last, 0, n(10, 500, 60)); // visible sliver stays
        push_culled(&mut out, &mut last, 0, n(20, 300, 60));
        push_culled(&mut out, &mut last, 0, n(30, 900, 61));
        push_culled(&mut out, &mut last, 0, n(150, 900, 60));
        push_culled(&mut out, &mut last, 0, n(240, 1000, 60));
        let got: Vec<_> = out.iter().map(|n| (n.start_us, n.end_us, n.pitch)).collect();
        assert_eq!(got, [(0, 500, 60), (10, 500, 60), (20, 300, 60), (30, 900, 61), (150, 900, 60), (240, 1000, 60)]);
    }

    fn test_song() -> VisualSong {
        let mut file = b"MThd\0\0\0\x06\0\x01\0\x03\x01\xe0".to_vec();
        for track in 0..3 {
            let body = [0, 0x90 | track, 60, 100, 0x9e, 0, 0x80 | track, 60, 0, 0, 0xff, 0x2f, 0];
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(body.len() as u32).to_be_bytes());
            file.extend_from_slice(&body);
        }
        let midi = Arc::new(parser::MidiFile::parse_stream(
            Box::new(parser::Plain(std::io::Cursor::new(file))), 127, &parser::Progress::default(),
        ).unwrap());
        let tempo = Arc::new(song::TempoMap::from_midi(&midi));
        VisualSong::new(Arc::new(SongData { path: String::new(), midi, tempo, load_time: Duration::ZERO, seek: Default::default() }))
    }

    /// A 256-key file decodes to notes on keys 128..=255, the pitch range covers them, and
    /// every key lands in its own column (the keyboard is 256 wide).
    #[test]
    fn keys_above_127_are_decoded_and_laid_out() {
        let keys = [60u8, 128, 155, 200, 255];
        let mut file = b"MThd\0\0\0\x06\0\x01\0\x01\x01\xe0".to_vec();
        let mut body = vec![];
        for &k in &keys { body.extend_from_slice(&[0, 0x90, k, 100, 0x9e, 0, 0x80, k, 0]); }
        body.extend_from_slice(&[0, 0xff, 0x2f, 0]);
        file.extend_from_slice(b"MTrk");
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend_from_slice(&body);
        let midi = Arc::new(parser::MidiFile::parse_stream(
            Box::new(parser::Plain(std::io::Cursor::new(file))), 127, &parser::Progress::default(),
        ).unwrap());
        assert_eq!(midi.pitch_range, Some((60, 255)));
        let tempo = Arc::new(song::TempoMap::from_midi(&midi));
        let song = VisualSong::new(Arc::new(SongData { path: String::new(), midi, tempo, load_time: Duration::ZERO, seek: Default::default() }));
        assert_eq!((song.pitch_min, song.pitch_max), (21, 255));
        let mut readers = vec![Place::default(); song.data.midi.tracks.len()];
        let (by_key, _) = decode_keys(&song.data, &mut readers, 0, 100_000_000, None, None);
        for &k in &keys { assert_eq!(by_key[k as usize].len(), 1, "key {k}"); assert!(by_key[k as usize].iter().all(|n| n.pitch == k)); }
        assert_eq!(by_key.iter().map(|v| v.len()).sum::<usize>(), keys.len());
        let columns = ui::key_columns(true, song.pitch_min, song.pitch_max);
        for w in keys.windows(2) { assert!(columns[w[0] as usize].0 < columns[w[1] as usize].0); }
    }

    fn indexed(mut notes: Vec<NoteSegment>, force_pixels: bool) -> VisibleNotes {
        if force_pixels {
            // Outside this test's view; enough notes to exercise the dense path.
            notes.extend((0..4500).map(|_| NoteSegment { source: 0,
                start_us: 9_000_000, end_us: 10_000_000, track: 0, channel: 0, pitch: 59,
            }));
        }
        notes.sort_by_key(|n| (n.start_us, n.track));
        let mut visible = VisibleNotes { window: notes.into(), ..Default::default() };
        visible.index_notes(0);
        visible
    }

    /// Simple painter's algorithm at pixel centres, including the shader's clipped
    /// geometry, minimum length and border shading. Input is back to front.
    fn raster(
        song: &VisualSong, notes: &[NoteSegment], now: u64, speed: f32,
        height: u32, piano: bool, flat: bool, upwards: bool,
    ) -> Vec<[u8; 3]> {
        raster_with(song, notes, now, speed, height, piano, flat, upwards, false)
    }

    /// `flattened`: segments carry their whole note's length in `source` (thin notes darken
    /// by that, not by the visible piece).
    fn raster_with(
        song: &VisualSong, notes: &[NoteSegment], now: u64, speed: f32,
        height: u32, piano: bool, flat: bool, upwards: bool, flattened: bool,
    ) -> Vec<[u8; 3]> {
        let width = 48;
        let columns = key_columns(piano, 59, 62);
        let mut pixels = vec![[0; 3]; width * height as usize];
        let passes = if piano { 2 } else { 1 };
        for note in (0..passes).flat_map(|pass| notes.iter().filter(move |n| {
            !piano || is_black_key(n.pitch) == (pass == 1)
        })) {
            if note.start_us >= now + (speed as f64 * 1e6) as u64 || note.end_us + NOTE_HOLD_MICROS <= now { continue; }
            // Whole rows of a grid fixed in song time (see the note shader's `row_mode` 1).
            let px = speed as f64 * 1e6 / height as f64;
            let phase = (now as f64 / px).rem_euclid(1.0);
            let (cut_start, cut_end) = (note.channel & NO_START_BORDER != 0, note.channel & NO_END_BORDER != 0);
            let s = (note.start_us as f64 - now as f64 - if cut_start { 2.0 } else { 0.0 }) / px;
            let e = (rendered_end(note) as f64 - now as f64 + if cut_end { 2.0 } else { 0.0 }) / px;
            let first = (s + phase - 0.5).ceil() - phase;
            let mut last = ((e + phase - 0.5).ceil() - phase).max(first);
            if !cut_start && !cut_end { last = last.max(first + 1.0); }
            let rows = |r: f64| r.clamp(0.0, 2.0 * height as f64).min(height as f64) as f32;
            let (y0, y1) = (rows(first), rows(last));
            let (c0, c1) = (1.0 - 2.0 * y0 / height as f32, 1.0 - 2.0 * y1 / height as f32);
            let (left, right) = columns[note.pitch as usize];
            let x0 = left * width as f32;
            let x1 = right * width as f32;
            let color = song.color_for(note);
            for y in 0..height as usize {
                let cy = y as f32 + 0.5;
                if cy < y0 || cy >= y1 { continue; }
                let v = (cy - y0) / (y1 - y0);
                for x in 0..width {
                    let cx = x as f32 + 0.5;
                    if cx < x0 || cx >= x1 { continue; }
                    let u = (cx - x0) / (x1 - x0);
                    let hx = 1.0 / (x1 - x0).max(1.0);
                    let hy = 1.0 / (y1 - y0).max(1.0);
                    let (start_border, end_border) = (note.channel & NO_START_BORDER == 0, note.channel & NO_END_BORDER == 0);
                    let border = u < hx || u > 1.0 - hx || (start_border && v < hy) || (end_border && v > 1.0 - hy);
                    let measured = if flattened { note.source as f32 / 1e6 / speed * height as f32 * 2.0 } else { (c0 - c1).abs() * height as f32 };
                    let dark = border || measured < 7.0;
                    let shade = |c: u8| if flat { c } else {
                        let c = c as f32 / 255.0;
                        (c * c * if dark { 0.4 } else { 1.0 } * 255.0).round() as u8
                    };
                    let y = if upwards { height as usize - 1 - y } else { y };
                    pixels[y * width + x] = [shade(color.r()), shade(color.g()), shade(color.b())];
                }
            }
        }
        pixels
    }

    fn assert_raster_equal(song: &VisualSong, visible: &mut VisibleNotes, now: u64, speed: f32, height: u32) {
        visible.select_pixels(now, now + (speed as f64 * 1e6) as u64, speed, height, Perspective::OFF);
        let selected: Vec<_> = visible.selected.iter().map(|&i| visible.window[i]).collect();
        for by_channel in [false, true] {
            for piano in [false, true] {
                for flat in [false, true] {
                    for upwards in [false, true] {
                        assert_eq!(
                            raster(song, &selected, now, speed, height, piano, flat, upwards),
                            raster(song, &visible.window.iter().copied().collect::<Vec<_>>(), now, speed, height, piano, flat, upwards),
                            "now={now}, speed={speed}, height={height}, channel={by_channel}, piano={piano}, flat={flat}, up={upwards}",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn pixel_culling_preserves_three_track_layers_and_colours() {
        let song = test_song();
        let n = |start_us, end_us, track, pitch| NoteSegment { source: 0, start_us, end_us, track, channel: track as u8, pitch };
        let notes = vec![
            n(0, 100_000, 0, 60), n(20, 100_000, 1, 60), n(20, 40_000, 2, 60),
            n(50_500, 99_000, 0, 60), n(1000, 90_000, 1, 61), n(1000, 20_000, 2, 61),
        ];
        let mut visible = indexed(notes, true);
        for now in [0, 1, 17, 1539] {
            for height in [16, 64, 1024] { assert_raster_equal(&song, &mut visible, now, 0.1, height); }
        }
        visible.select_pixels(0, 100_000, 0.1, 64, Perspective::OFF);
        let surviving: Vec<_> = visible.selected.iter().map(|&i| visible.window[i]).filter(|n| n.pitch == 60).collect();
        assert_eq!(surviving.iter().map(|n| (n.start_us, n.end_us, n.track)).collect::<Vec<_>>(),
            [(20, 100_000, 1), (20, 40_000, 2), (50_500, 99_000, 0)]);
        let mut instances = Arc::new(gpu::InstanceRing::default());
        build_note_instances(&song, &mut visible, 0, 100_000, 0.1, 64, false, crate::Perspective::OFF, &mut instances);
        for instance in instances.iter().filter(|n| n.key_color & 255 == 60) {
            let start = instance.start_us[0] as u64;
            let note = surviving.iter().find(|n| n.start_us == start &&
                ((n.end_us - n.start_us) as f32 / 1e6).max(0.000_1) == instance.len &&
                ((song.color_for(n).r() as u32) << 24 |
                 (song.color_for(n).g() as u32) << 16 |
                 (song.color_for(n).b() as u32) << 8 | 60) == instance.key_color);
            assert!(note.is_some(), "surviving instance must keep its original colour and span");
        }
    }

    #[test]
    fn pixel_culling_matches_the_painter_on_dense_notes_and_close_zoom() {
        let song = test_song();
        let mut seed = 7u64;
        let notes = (0..7000).map(|i| {
            seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
            let start_us = seed % 1_000_000;
            NoteSegment { source: 0,
                start_us, end_us: start_us + (seed >> 20) % 100_000,
                track: i % 3, channel: (i % 3) as u8, pitch: 60 + (i % 3) as u8,
            }
        }).collect();
        let mut visible = indexed(notes, false);
        for (now, speed) in [(0, 1.0), (333_333, 0.2), (777_777, 0.01)] {
            assert_raster_equal(&song, &mut visible, now, speed, 48);
        }
    }

    #[test]
    fn scrolling_row_cache_matches_the_painter_frame_after_frame() {
        let song = test_song();
        let mut seed = 99u64;
        let notes = (0..7000).map(|i| {
            seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
            let start_us = seed % 3_000_000;
            NoteSegment { source: 0,
                start_us, end_us: start_us + (seed >> 20) % 300_000,
                track: i % 3, channel: (i % 3) as u8, pitch: 60 + (i % 2) as u8,
            }
        }).collect();
        let mut visible = indexed(notes, false);
        // Same zoom, small steps (the cache shifts), then a jump past the whole viewport.
        for now in (0..40).map(|f| f * 16_667).chain([2_000_000, 2_016_667]) {
            assert_raster_equal(&song, &mut visible, now, 1.0, 48);
        }
    }

    #[test]
    fn zoom_restores_subpixel_notes_and_unchanged_instances_are_reused() {
        let song = test_song();
        let mut visible = indexed((0..5000).map(|i| NoteSegment { source: 0,
            start_us: i * 100, end_us: i * 100 + 100, track: (i % 3) as u16,
            channel: (i % 3) as u8, pitch: 60,
        }).collect(), false);
        let mut instances = Arc::new(gpu::InstanceRing::default());
        build_note_instances(&song, &mut visible, 0, 500_000, 0.5, 100, true, crate::Perspective::OFF, &mut instances);
        let coarse = instances.clone();
        build_note_instances(&song, &mut visible, 0, 500_000, 0.5, 100, true, crate::Perspective::OFF, &mut instances);
        assert!(Arc::ptr_eq(&coarse, &instances));
        build_note_instances(&song, &mut visible, 0, 500_000, 0.5, 10_000, true, crate::Perspective::OFF, &mut instances);
        assert!(instances.len() > coarse.len() * 10, "{} vs {}", instances.len(), coarse.len());
        assert_raster_equal(&song, &mut visible, 123_456, 0.01, 48);
    }

    #[test]
    fn seek_rewind_parallel_decode_and_sweep_keep_the_same_notes() {
        let song = test_song();
        let mut stepped = VisibleNotes::default();
        stepped.advance(&song.data, 0, 1_000_000, 1000);
        stepped.advance(&song.data, 2_000_000, 5_000_000, 3000); // jumped parallel path
        let mut fresh = VisibleNotes::default();
        fresh.advance(&song.data, 2_000_000, 5_000_000, 3000);
        // A jump no longer starts over, so a held note's real end arrives as an update a frame later.
        for _ in 0..200 {
            if stepped.window == fresh.window { break; }
            std::thread::sleep(Duration::from_millis(5));
            stepped.advance(&song.data, 2_000_000, 5_000_000, 3000);
        }
        assert_eq!(stepped.window, fresh.window);
        let mut a = Arc::new(gpu::InstanceRing::default());
        let mut b = Arc::new(gpu::InstanceRing::default());
        let build = |visible: &mut VisibleNotes, buf: &mut Arc<gpu::InstanceRing>, now| {
            build_note_instances(&song, visible, now, now + 3_000_000, 3.0, 900, true, crate::Perspective::OFF, buf);
        };
        build(&mut stepped, &mut a, 2_000_000);
        stepped.frames_since_sweep = 239;
        stepped.advance(&song.data, 2_000_000, 5_000_000, 3000);
        build(&mut stepped, &mut b, 2_000_000);
        assert_eq!(a, b);
        stepped.advance(&song.data, 0, 3_000_000, 10); // rewind, different zoom
        fresh = VisibleNotes::default();
        fresh.advance(&song.data, 0, 3_000_000, 10);
        build(&mut stepped, &mut a, 0);
        build(&mut fresh, &mut b, 0);
        assert_eq!(a, b);
    }

    #[test]
    fn worker_reset_discards_pending_batches_and_same_track_count_songs() {
        let song = test_song();
        let mut visible = VisibleNotes::default();
        visible.advance(&song.data, 2_000_000, 3_000_000, 1000);
        let generation = visible.generation;
        visible.worker.as_mut().unwrap().pending = Some(NoteBatch {
            generation, decoded_end: 9_000_000, updates: Vec::new(), notes: vec![NoteSegment { source: 0, start_us: 2_500_000, end_us: 9_000_000,
                track: 99, channel: 0, pitch: 60 }], through: 9_000_000,
        });
        visible.advance(&song.data, 0, 1_000_000, 1000);
        assert_ne!(visible.generation, generation);
        assert!(visible.window.iter().all(|n| n.track != 99));
        let generation = visible.generation;
        visible.advance(&test_song().data, 0, 1_000_000, 1000);
        assert_ne!(visible.generation, generation);
    }

    #[test]
    fn row_times_follow_the_perspective() {
        let even = row_times(0, 1.0, 100, Perspective::OFF);
        assert_eq!((even[0], even[99]), (5_000, 995_000));
        for far in [0.1, 0.3, 0.9] {
            let rows = row_times(0, 1.0, 100, Perspective { far, ..Perspective::OFF });
            assert!(rows.windows(2).all(|w| w[0] < w[1]) && rows[99] < 1_000_000, "{far}: {rows:?}");
            let (bottom, top) = (rows[1] - rows[0], rows[99] - rows[98]);
            if far == 0.3 { assert!(top > 5 * bottom, "{bottom} {top}"); }
        }
    }

    #[test]
    fn blocks_stand_as_high_on_screen_at_any_far_width() {
        let rise = |far: f32| { let p = Perspective::new(far, 0.15).blocks(); p.lift(0.2, p.near, p.block).1 - p.lift(0.2, p.near, 0.0).1 };
        for far in [0.1, 0.3, 0.9] {
            let p = Perspective::new(far, 0.15);
            assert!((rise(far) - BLOCK_H / p.near).abs() < 1e-4, "far {far}: {}", rise(far));
        }
    }

    #[test]
    fn lifted_points_rise_toward_the_camera() {
        let p = Perspective::new(0.3, 0.15);
        assert_eq!(p.lift(0.2, 1.5, 0.0), p.point(0.2, 1.5), "height 0 is the plane");
        let (x, y) = p.lift(0.2, 1.5, BLOCK_H);
        assert_eq!(x, p.point(0.2, 1.5).0, "lifting keeps x");
        assert!(y > p.point(0.2, 1.5).1, "a lifted point sits higher");
        assert!(p.lift(0.2, 3.0, BLOCK_H).1 - p.point(0.2, 3.0).1 < y - p.point(0.2, 1.5).1, "and less so farther away");
    }

    #[test]
    fn row_times_start_at_the_keyboard_line() {
        // A keyboard a fifth of the view high: the keyboard line is deeper than the screen's edge.
        let p = Perspective::new(0.3, 0.2);
        assert!(p.near > 1.0 && (p.y_total(p.near) - 0.2).abs() < 1e-5, "{p:?}");
        let rows = row_times(0, 1.0, 100, p);
        assert!(rows.windows(2).all(|w| w[0] < w[1]), "{rows:?}");
        assert!(rows[0] < 10_000 && rows[99] > 980_000 && rows[99] < 1_000_000, "{} {}", rows[0], rows[99]);
        // The plane is continuous: the keyboard line's width is 1/near of the screen.
        let (left, _) = p.point(0.0, p.near);
        assert!((left - (0.5 - 0.5 / p.near)).abs() < 1e-6);
    }

    /// About 5,000 overlapping notes on keys 59..=62 over 0..5 s.
    fn random_notes(seed: u64) -> Vec<NoteSegment> {
        let mut seed = seed;
        let mut rand = move |m: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % m };
        (0..5_000).map(|_| {
            let start = rand(5_000_000);
            NoteSegment { source: 0, start_us: start, end_us: start + 2_000 + rand(400_000), track: rand(8) as u16, channel: 0, pitch: 59 + rand(4) as u8 }
        }).collect()
    }

    #[test]
    fn perspective_culling_keeps_every_row_winner() {
        let mut visible = indexed(random_notes(7), true);
        visible.select_pixels(0, 5_000_000, 5.0, 200, Perspective { far: 0.3, ..Perspective::OFF });
        assert!(visible.dense(5.0, 200));
        let selected: std::collections::HashSet<_> = visible.selected.iter().copied().collect();
        for time in row_times(0, 5.0, 200, Perspective { far: 0.3, ..Perspective::OFF }) {
            for pitch in 59..=62 {
                let newest = visible.window.entries().filter(|(_, n)| n.pitch == pitch && n.start_us <= time && time < n.end_us).map(|(i, _)| i).max();
                if let Some(i) = newest { assert!(selected.contains(&i), "key {pitch} at {time} us: note {i} missing"); }
            }
        }
    }

    #[test]
    fn few_visible_notes_skip_the_row_step() {
        let mut visible = indexed(random_notes(7), true);
        assert!(visible.dense(5.0, 200));
        visible.last_visible = 40; // a sparse frame drew 40 notes; held pages still count thousands
        assert!(!visible.dense(5.0, 200));
    }

    #[test]
    fn switching_row_sampling_rebuilds_the_rows() {
        let mut visible = indexed(random_notes(9), true);
        for far in [0.0, 0.3, 0.0] { visible.select_pixels(0, 5_000_000, 5.0, 200, Perspective { far, ..Perspective::OFF }); }
        let mut fresh = indexed(random_notes(9), true);
        fresh.select_pixels(0, 5_000_000, 5.0, 200, Perspective::OFF);
        assert_eq!(visible.selected, fresh.selected);
    }

    #[test]
    fn identical_packed_tracks_only_drop_fully_hidden_earlier_copies() {
        let mut file = b"MThd\0\0\0\x06\0\x01\0\x03\x01\xe0".to_vec();
        for delta in [0, 0, 1] {
            let body = [delta, 0x90, 60, 100, 0x9e, 0, 0x80, 60, 0, 0, 0xff, 0x2f, 0];
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(body.len() as u32).to_be_bytes());
            file.extend(body);
        }
        let midi = Arc::new(parser::MidiFile::parse_stream(Box::new(parser::Plain(std::io::Cursor::new(file))),
            127, &parser::Progress::default()).unwrap());
        let tempo = Arc::new(song::TempoMap::from_midi(&midi));
        let data = SongData { path: String::new(), midi, tempo, load_time: Duration::ZERO, seek: Default::default() };
        let enabled = render_tracks(&data);
        assert_eq!(enabled, [false, true, true]);
        let readers = vec![Place::default(); data.midi.tracks.len()];
        let exact = decode_notes(&data, &mut readers.clone(), 0, 20_000_000);
        let culled = decode_tracks(&data, &mut readers.clone(), 0, 20_000_000, Some(&enabled));
        assert_eq!(exact.notes, culled.notes);
    }

    fn flatten_all(notes: &[NoteSegment], horizon: u64) -> Vec<NoteSegment> {
        let mut keys: Vec<_> = (0..crate::KEYS).map(|_| FlattenKey::default()).collect();
        let mut sorted = notes.to_vec();
        sorted.sort_by_key(|n| n.start_us); // stable: ties keep track order
        flatten_chunk(&mut keys, Decoded::new(sorted), horizon, 0).notes
    }

    #[test]
    fn flatten_hides_covered_notes_and_exposes_the_older_tail() {
        let n = |start_us, end_us, source| NoteSegment { source, start_us, end_us, track: source as u16, channel: 0, pitch: 60 };
        // A 0..100, B 20..50 on top, C 30..40 on top of B, D 10..20 fully hidden by B? (no: D ends before B).
        let notes = [n(0, 100_000, 0), n(20_000, 50_000, 1), n(30_000, 40_000, 2), n(60_000, 70_000, 3), n(65_000, 66_000, 4)];
        let flat = flatten_all(&notes, 1_000_000);
        let view: Vec<_> = flat.iter().map(|s| (s.start_us, s.end_us, s.track as u32, s.channel)).collect();
        // A until B starts (cut: no end border), B until C (cut), C whole, B resumes (no start border),
        // A resumes (no start border), D over A, E over D inside it, D resumes, A resumes.
        assert_eq!(view, [
            (0, 20_000, 0, NO_END_BORDER), (20_000, 30_000, 1, NO_END_BORDER), (30_000, 40_000, 2, 0),
            (40_000, 50_000, 1, NO_START_BORDER), (50_000, 60_000, 0, NO_START_BORDER | NO_END_BORDER),
            (60_000, 65_000, 3, NO_END_BORDER), (65_000, 66_000, 4, 0), (66_000, 70_000, 3, NO_START_BORDER),
            (70_000, 100_000, 0, NO_START_BORDER),
        ]);
    }

    #[test]
    fn flatten_drops_a_note_covered_from_its_start() {
        let n = |start_us, end_us, source| NoteSegment { source, start_us, end_us, track: source as u16, channel: 0, pitch: 60 };
        // The later track wins an equal start; the earlier note is never visible.
        let flat = flatten_all(&[n(0, 10_000, 0), n(0, 20_000, 1)], 1_000_000);
        assert_eq!(flat.iter().map(|s| (s.start_us, s.end_us, s.track)).collect::<Vec<_>>(), [(0, 20_000, 1)]);
    }

    #[test]
    fn flatten_extends_an_open_segment_across_chunks() {
        let n = |start_us, end_us| NoteSegment { source: 0, start_us, end_us, track: 0, channel: 0, pitch: 60 };
        let mut keys: Vec<_> = (0..crate::KEYS).map(|_| FlattenKey::default()).collect();
        let first = flatten_chunk(&mut keys, Decoded::new(vec![n(10, 300)]), 100, 0);
        assert_eq!(first.notes.len(), 1);
        assert_eq!((first.notes[0].start_us, first.notes[0].end_us), (10, 100));
        assert_eq!(first.notes[0].channel, NO_END_BORDER);
        let second = flatten_chunk(&mut keys, Decoded::new(Vec::new()), 200, 0);
        assert!(second.notes.is_empty());
        assert_eq!(second.updates.len(), 1);
        assert_eq!(note_id(&second.updates[0]), note_id(&first.notes[0]));
        assert_eq!(second.updates[0].end_us, 200);
        // The note's real end closes the segment with an end border.
        let third = flatten_chunk(&mut keys, Decoded::new(Vec::new()), 400, 0);
        assert_eq!(third.updates.len(), 1);
        assert_eq!((third.updates[0].end_us, third.updates[0].channel), (300, 0));
        assert!(flatten_chunk(&mut keys, Decoded::new(Vec::new()), 500, 0).updates.is_empty());
    }

    #[test]
    fn flatten_matches_the_unflattened_painter() {
        let song = test_song();
        let mut seed = 7u64;
        let mut rand = move |m: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % m };
        // Overlapping notes on four keys and three tracks. Every note is taller than the
        // 7 px "thin note" threshold at the heights below: pieces of a thin note do not darken.
        let notes: Vec<_> = (0..400).map(|_| {
            let start = rand(90_000);
            let track = rand(3);
            NoteSegment { source: track as u32, start_us: start, end_us: start + 20_000 + rand(40_000),
                track: track as u16, channel: track as u8, pitch: 59 + rand(4) as u8 }
        }).collect();
        let mut sorted = notes.clone();
        sorted.sort_by_key(|n| (n.start_us, n.source));
        let flat = flatten_all(&sorted, 1_000_000);
        for key in 59..63 {
            let mut on_key: Vec<_> = flat.iter().filter(|s| s.pitch == key).collect();
            on_key.sort_by_key(|s| s.start_us);
            assert!(on_key.windows(2).all(|w| w[0].end_us <= w[1].start_us), "segments overlap on key {key}");
        }
        for height in [64, 300] {
            for now in [0, 5_000, 23_456] {
                for by_channel in [false, true] {
                    for piano in [false, true] {
                        let a = raster_with(&song, &flat, now, 0.1, height, piano, false, false, true);
                        let b = raster(&song, &sorted, now, 0.1, height, piano, false, false);
                        let differing: Vec<_> = a.iter().zip(&b).enumerate().filter(|(_, (x, y))| x != y).map(|(i, _)| (i / 48, i % 48)).take(5).collect();
                        assert!(differing.is_empty(), "height={height} now={now} channel={by_channel} piano={piano}: first differing (row, col) {differing:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn flatten_matches_the_painter_for_stacked_restrikes() {
        let song = test_song();
        // Ten-second notes restruck every 8.8 ms on one key: the newest one is cut after a few rows.
        let notes: Vec<_> = (0..400u64).map(|i| NoteSegment { source: 0, start_us: i * 8_800, end_us: i * 8_800 + 10_000_000,
            track: 0, channel: 0, pitch: 60 }).collect();
        let flat = flatten_all(&notes, 100_000_000);
        for height in [64, 300, 900] {
            for now in [3_500_000, 3_502_000, 3_505_000] {
                let a = raster_with(&song, &flat, now, 5.0, height, false, false, false, true);
                let b = raster(&song, &notes, now, 5.0, height, false, false, false);
                let differing: Vec<_> = a.iter().zip(&b).enumerate().filter(|(_, (x, y))| x != y).map(|(i, _)| (i / 48, i % 48)).take(4).collect();
                assert!(differing.is_empty(), "height={height} now={now}: first differing (row, col) {differing:?}");
            }
        }
    }

    #[test]
    fn chunked_flatten_with_updates_equals_one_pass() {
        let mut seed = 99u64;
        let mut rand = move |m: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % m };
        let mut notes: Vec<_> = (0..600).map(|_| {
            let start = rand(200_000);
            let track = rand(3);
            NoteSegment { source: track as u32, start_us: start, end_us: start + 1_000 + rand(120_000),
                track: track as u16, channel: track as u8, pitch: 58 + rand(5) as u8 }
        }).collect();
        notes.sort_by_key(|n| (n.start_us, n.source));
        let mut whole = flatten_all(&notes, 10_000_000);
        // Same notes fed 7 ms at a time; a consumer keeps segments by id and applies updates.
        let mut keys: Vec<_> = (0..crate::KEYS).map(|_| FlattenKey::default()).collect();
        let mut store: std::collections::HashMap<NoteId, NoteSegment> = Default::default();
        let step = 7_000u64;
        let mut horizon = step;
        while horizon < 400_000 {
            let chunk: Vec<_> = notes.iter().copied().filter(|n| n.start_us < horizon && n.start_us >= horizon - step).collect();
            let out = flatten_chunk(&mut keys, Decoded::new(chunk), horizon, 0);
            for u in out.updates { assert!(store.insert(note_id(&u), u).is_some(), "update for a segment never sent: {u:?}"); }
            for n in out.notes { assert!(store.insert(note_id(&n), n).is_none(), "segment sent twice: {n:?}"); }
            horizon += step;
        }
        let mut chunked: Vec<_> = store.into_values().collect();
        let key = |n: &NoteSegment| (n.pitch, n.start_us, n.track);
        chunked.sort_by_key(key);
        whole.sort_by_key(key);
        assert_eq!(chunked.len(), whole.len());
        for (a, b) in chunked.iter().zip(&whole) { assert_eq!(a, b); }
    }

    /// A format-1 file of `tracks` tracks with random overlapping notes on keys 59-62.
    pub(crate) fn overlapping_song(tracks: usize, notes: usize, seed: u64) -> VisualSong {
        let mut seed = seed;
        let mut rand = move |m: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % m };
        let mut file = b"MThd\0\0\0\x06\0\x01".to_vec();
        file.extend_from_slice(&(tracks as u16).to_be_bytes());
        file.extend_from_slice(&480u16.to_be_bytes()); // 120 BPM: ~1042 us per tick
        for track in 0..tracks {
            let mut events: Vec<(u64, u8, u8)> = Vec::new();
            for _ in 0..notes {
                let start = rand(5_000);
                let key = 59 + rand(4) as u8;
                events.push((start, 0x90 | track as u8, key));
                events.push((start + 5 + rand(1_500), 0x80 | track as u8, key));
            }
            events.sort_by_key(|e| (e.0, e.1 >> 4)); // offs (8) before ons (9) at a tick
            let mut body = Vec::new();
            let mut last = 0;
            for (tick, status, key) in events {
                let mut delta = tick - last;
                last = tick;
                let mut bytes = vec![(delta & 127) as u8];
                delta >>= 7;
                while delta > 0 { bytes.push((delta & 127) as u8 | 128); delta >>= 7; }
                body.extend(bytes.iter().rev());
                body.extend_from_slice(&[status, key, if status >> 4 == 9 { 100 } else { 0 }]);
            }
            body.extend_from_slice(&[0, 0xff, 0x2f, 0]);
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(body.len() as u32).to_be_bytes());
            file.extend(body);
        }
        let midi = Arc::new(parser::MidiFile::parse_stream(
            Box::new(parser::Plain(std::io::Cursor::new(file))), 127, &parser::Progress::default(),
        ).unwrap());
        let tempo = Arc::new(song::TempoMap::from_midi(&midi));
        VisualSong::new(Arc::new(SongData { path: String::new(), midi, tempo, load_time: Duration::ZERO, seek: Default::default() }))
    }

    #[test]
    fn flatten_pipeline_matches_the_exact_painter_frame_after_frame() {
        let song = overlapping_song(3, 250, 5);
        let mut readers = vec![Place::default(); song.data.midi.tracks.len()];
        let mut exact = decode_notes(&song.data, &mut readers, 0, 30_000_000).notes;
        exact.sort_by_key(|n| (n.start_us, n.source));
        let mut visible = VisibleNotes::default();
        assert!(visible.collapse_overlaps);
        let speed = 0.5f32;
        let mut now = 0u64;
        let mut jumped = false;
        while now < 5_400_000 {
            let end = now + (speed as f64 * 1e6) as u64;
            visible.advance(&song.data, now, end, 5000);
            // Covered once the frontier passed the window, or the next waiting batch starts beyond it.
            let cutoff = song.data.tempo.tick_to_time_with_cache(song.data.tempo.time_to_tick(end), &mut Default::default()); // as `advance` rounds it
            let covered = |v: &VisibleNotes| v.through >= end || v.worker.as_ref().is_some_and(|w|
                w.pending.as_ref().is_some_and(|b| b.notes.first().is_some_and(|n| n.start_us >= cutoff)));
            for _ in 0..2000 {
                if covered(&visible) { break; }
                std::thread::sleep(Duration::from_millis(1));
                visible.advance(&song.data, now, end, 5000);
            }
            assert!(covered(&visible), "worker never caught up at {now}: through={} end={end} first pending start={:?}", visible.through, visible.worker.as_ref().and_then(|w| w.pending.as_ref()).map(|b| b.notes.first().map(|n| n.start_us)));
            let flat: Vec<_> = visible.window.iter().copied().collect();
            for height in [100, 300] {
                let a = raster_with(&song, &flat, now, speed, height, false, false, false, true);
                let b = raster(&song, &exact, now, speed, height, false, false, false);
                // Within 8 rows of either window edge the reference darkens and outlines any note
                // its clamped quad makes thin or cuts off; a piece of a longer note does neither.
                let differing: Vec<_> = a.iter().zip(&b).enumerate().filter(|(i, (x, y))| x != y && (8..height as usize - 8).contains(&(i / 48)))
                    .map(|(i, _)| (i / 48, i % 48)).take(3).collect();
                if let Some(&(row, col)) = differing.first() {
                    let t = now as f64 + (row as f64 + 0.5) / height as f64 * speed as f64 * 1e6;
                    let near = |notes: &[NoteSegment]| notes.iter().filter(|n| n.pitch == 59 + (col / 12) as u8 && (n.start_us as f64) < t + 3000.0 && n.end_us as f64 > t - 3000.0)
                        .map(|n| (n.start_us, n.end_us, n.source, n.channel)).collect::<Vec<_>>();
                    panic!("now={now} height={height}: first differing (row, col) {differing:?}, row time {t:.0}
 flat: {:?}
 exact: {:?}", near(&flat), near(&exact));
                }
            }
            // One step of 1.7 s (a seek, or a stall) in the middle: no rescan, same pixels.
            now += if now >= 1_000_000 && !jumped { jumped = true; 1_700_000 } else { 33_000 };
        }
        assert!(jumped);
    }

    #[test]
    fn no_overlap_flatten_matches_exact_notes_and_pixels() {
        let song = test_song();
        let mut readers = vec![Place::default(); song.data.midi.tracks.len()];
        let enabled = render_tracks(&song.data);
        let exact = decode_tracks(&song.data, &mut readers, 0, 20_000_000, Some(&enabled)).notes;
        let fields = |notes: &[NoteSegment]| notes.iter().map(|n| (n.start_us, n.end_us, n.track, n.channel, n.pitch)).collect::<Vec<_>>();
        assert_eq!(fields(&flatten_all(&exact, 20_000_000)), fields(&exact));
        let mut visible = indexed(exact, false);
        assert_raster_equal(&song, &mut visible, 123_456, 3.0, 900);
    }

    #[test]
    fn equal_start_batches_preserve_track_order() {
        let song = test_song();
        let mut readers = vec![Place::default(); song.data.midi.tracks.len()];
        let decoded = decode_notes(&song.data, &mut readers, 0, 1_000_000);
        // Identical spans on all three tracks: highest track must win.
        assert_eq!(decoded.notes.len(), 1);
        assert_eq!(decoded.notes[0].track, 2);
        assert_eq!(decoded.notes[0].start_us, 0);
    }

    #[test]
    fn mass_page_expiry_is_spread_over_frames() {
        // One sustained note pins every page; when it ends they are all due at once.
        let pages = 700;
        let note = |i: usize| NoteSegment { source: 0, start_us: i as u64, end_us: 1_000_000,
            track: 0, channel: 0, pitch: 60 };
        let mut window = NoteWindow::from((0..NOTE_PAGE * pages).map(note).collect::<Vec<_>>());
        let mut calls = 0;
        while window.live > 0 {
            let before = window.live;
            window.expire(2_000_000);
            assert!(before - window.live <= 256 * NOTE_PAGE, "released too many pages in one frame");
            calls += 1;
            assert!(calls < 100);
        }
        assert!(calls >= 3);
        let mut ranges = 0;
        while window.retired_range().is_some() { ranges += 1; }
        assert_eq!(ranges, pages);
    }

    #[test]
    fn expired_pages_preserve_note_ids_and_partial_tail_reuse() {
        let count = NOTE_PAGE * 2 + 37;
        let note = |i: usize| NoteSegment { source: 0,
            start_us: i as u64, end_us: if i < NOTE_PAGE { i as u64 + 10 } else { 1_000_000 },
            track: 0, channel: 0, pitch: 60,
        };
        let mut window = NoteWindow::from((0..count).map(note).collect::<Vec<_>>());
        // The first page's notes are each 10 us long: their total leaves with them.
        assert_eq!(window.expire(20_000).1, NOTE_PAGE as u64 * 10);
        assert!(window.get(0).is_none());
        assert_eq!(window[NOTE_PAGE], note(NOTE_PAGE));
        assert_eq!(window.iter().count(), NOTE_PAGE + 37);
        window.expire(1_100_000);
        let fresh = NoteSegment { start_us: 2_000_000, end_us: 2_100_000, ..note(0) };
        window.extend(vec![fresh]);
        assert_eq!(window.len(), count + 1);
        assert_eq!(window[count], fresh);
        assert_eq!(window.iter().count(), 1);
        assert_eq!(window.entries_range(0, count - 1).count(), 0);
        let mut retired = Vec::new();
        while let Some((first, end)) = window.retired_range() { retired.extend(first..end); }
        assert_eq!(retired, (0..count).collect::<Vec<_>>());
    }

    #[test]
    fn page_expiration_and_index_cleanup_keep_cached_pixels_equal() {
        let song = test_song();
        let notes = (0..20_000u64).map(|i| NoteSegment { source: 0,
            start_us: i * 10, end_us: i * 10 + 100_000 + i % 1000,
            track: (i % 3) as u16, channel: (i % 3) as u8, pitch: 60 + (i % 12) as u8,
        }).collect();
        let mut visible = indexed(notes, false);
        let mut instances = Arc::new(gpu::InstanceRing::default());
        build_note_instances(&song, &mut visible, 260_000, 760_000, 0.5, 100, true, crate::Perspective::OFF, &mut instances);
        let mut readers = vec![Place::default(); song.data.midi.tracks.len()];
        decode_notes(&song.data, &mut readers, 0, 20_000_000);
        visible.worker = Some(DecodeWorker::new(song.data.clone(), readers, 20_000_000, visible.generation, None, Vec::new(), render_tracks(&song.data)));
        visible.through = 20_000_000;
        visible.time_us = 260_000;
        visible.advance(&song.data, 280_000, 780_000, 5000);
        assert!(visible.window.get(0).is_none());
        assert!(visible.window.live < visible.window.len());
        for frame in 0..20 {
            assert_raster_equal(&song, &mut visible, 280_000 + frame * 1000, 0.5, 100);
        }
    }

    #[test]
    fn sparse_cache_expires_notes_and_updates_colour_on_palette_change() {
        let mut song = test_song();
        let mut visible = indexed(vec![
            NoteSegment { source: 0, start_us: 0, end_us: 2000, track: 1, channel: 2, pitch: 60 },
            NoteSegment { source: 0, start_us: 5000, end_us: 10_000, track: 1, channel: 2, pitch: 60 },
        ], false);
        let mut instances = Arc::new(gpu::InstanceRing::default());
        build_note_instances(&song, &mut visible, 0, 10_000, 0.01, 100, false, crate::Perspective::OFF, &mut instances);
        assert_eq!(instances.len(), 2);
        build_note_instances(&song, &mut visible, 4000, 14_000, 0.01, 100, false, crate::Perspective::OFF, &mut instances);
        assert_eq!(instances.len(), 1);
        let old_colour = instances[0].key_color;
        song.set_palette(theme::NotePalette::Pitch, &[], 7);
        visible.instance_ring_id = u64::MAX; // what the UI does on a palette change
        let (active, _, colours) = build_note_instances(&song, &mut visible, 6000, 16_000, 0.01, 100, false, crate::Perspective::OFF, &mut instances);
        assert_ne!(old_colour, instances[0].key_color);
        assert!(active[60]);
        assert_eq!(colours[60], song.color_for(&visible.window[1]));
    }

    /// Notes that follow each other without a gap keep a key lit, and still each strike it, once.
    #[test]
    fn every_note_strikes_its_key_once() {
        let song = test_song();
        for height in [100, 4000] { // (few rows: queried row by row; many: note by note)
            let note = |i: u64, pitch| NoteSegment { source: 0, start_us: i * 20_000, end_us: (i + 1) * 20_000, track: 1, channel: 2, pitch };
            let mut visible = indexed((0..50).flat_map(|i| [note(i, 60), note(i, 61)]).collect(), false);
            let mut instances = Arc::new(gpu::InstanceRing::default());
            let (mut strikes, mut dark) = (0, 0);
            for f in 0..200u64 {
                let now = 1000 + f * 4000;
                let (active, struck, _) = build_note_instances(&song, &mut visible, now, now + 500_000, 0.5, height, false, crate::Perspective::OFF, &mut instances);
                strikes += struck[60] as usize;
                dark += !active[60] as usize;
                assert!(!struck[62] && struck[60] == struck[61]);
                // The same moment again (paused): no new strike.
                assert!(!build_note_instances(&song, &mut visible, now, now + 500_000, 0.5, height, false, crate::Perspective::OFF, &mut instances).1[60]);
            }
            assert_eq!((strikes, dark), (39, 0), "{height} rows"); // (those from 20 to 780 ms)
        }
    }
}
