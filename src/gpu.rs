use std::{mem, sync::{Arc, OnceLock, Weak, atomic::{AtomicBool, AtomicU64, Ordering}}, collections::BTreeMap};

use std::time::{Duration, Instant};

static PREPARE_NS: AtomicU64 = AtomicU64::new(0);
static PAINT_NS: AtomicU64 = AtomicU64::new(0);
/// Instance-slot diff + writes or the colour grid's fill (ns), draw-order build + diff + write (ns), `write_buffer` calls, bytes.
static UPLOAD: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// What `upload` did since the last `take_upload`, for `KIM_FRAMELOG`.
#[derive(Default, Clone, Copy)]
pub struct UploadStats { pub slots: Duration, pub order: Duration, pub writes: u64, pub bytes: u64 }

pub fn take_upload() -> UploadStats {
    let take = |i: usize| UPLOAD[i].swap(0, Ordering::Relaxed);
    UploadStats { slots: Duration::from_nanos(take(0)), order: Duration::from_nanos(take(1)), writes: take(2), bytes: take(3) }
}

/// CPU time the notes callback spent in `prepare` (upload) since the last call, for `KIM_FRAMELOG`.
pub fn take_prepare() -> Duration { Duration::from_nanos(PREPARE_NS.swap(0, Ordering::Relaxed)) }
/// The same for `paint` (recording the draw call).
pub fn take_paint() -> Duration { Duration::from_nanos(PAINT_NS.swap(0, Ordering::Relaxed)) }

/// Debug switches for finding where a frame goes: `KIM_NO_DRAW` uploads the notes but does
/// not draw them; `KIM_NO_NOTES` leaves the notes callback out altogether.
pub fn no_draw() -> bool { static F: OnceLock<bool> = OnceLock::new(); *F.get_or_init(|| std::env::var_os("KIM_NO_DRAW").is_some()) }
pub fn no_notes() -> bool { static F: OnceLock<bool> = OnceLock::new(); *F.get_or_init(|| std::env::var_os("KIM_NO_NOTES").is_some()) }

use bytemuck::{Pod, Zeroable};
use eframe::{egui, wgpu};
use egui::epaint::{PaintCallbackInfo, ViewportInPixels};
use egui_wgpu::{Callback, CallbackResources, CallbackTrait, ScreenDescriptor};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, Debug, PartialEq)]
pub struct NoteInstance {
    /// Absolute song microseconds, split so scrolling loses no f32 precision.
    pub start_us: [u32; 2],
    pub len: f32,
    pub key_color: u32,
}

impl NoteInstance {
    /// The key (0..=255).
    #[inline(always)]
    pub fn key(&self) -> usize { (self.key_color & 0x7F | self.start_us[1] >> 24 & 0x80) as usize }

    /// Pitch fills the low 7 bits of `key_color` (bit 7 = no start border), colour the top 24.
    /// Pitch bit 7 (keys 128..255 of a 256-key file) rides in the sign bit of the start's high word.
    /// A negative `len` means no end border (a piece of a longer note). The top 16 bits of
    /// the start's high word hold the whole note's length in seconds as a bfloat16, which the
    /// shader uses to darken thin notes; starts therefore must fit in 48 bits.
    pub fn new(note: &crate::NoteSegment, color: egui::Color32, whole_us: u64) -> Self {
        let len = ((note.end_us - note.start_us) as f32 / 1e6).max(0.000_1);
        let whole = (whole_us as f32 / 1e6).to_bits() >> 16;
        Self {
            start_us: [note.start_us as u32, ((note.start_us >> 32) as u32 & 0xFFFF) | whole << 16 | (note.pitch as u32 >> 7) << 31],
            // A cut end runs 2 us under the newer note that cut it (drawn in front), so a pixel
            // centre on the cut belongs to the newer note whatever the f32 rounding of the edge.
            len: if note.channel & crate::NO_END_BORDER != 0 { -(len + 2e-6) } else { len },
            key_color: (note.pitch & 0x7F) as u32 | if note.channel & crate::NO_START_BORDER != 0 { 0x80 } else { 0 }
                | ((color.r() as u32) << 24) | ((color.g() as u32) << 16) | ((color.b() as u32) << 8),
        }
    }
}

/// Stable instance slots plus a small front-to-back draw list. Slots survive
/// pixel-selection changes and are reused only after their note expires.
#[derive(Clone, Copy, Debug)]
struct SlotMeta { end: u64, version: u64, drawn: u64 }

#[derive(Clone, Debug)]
pub struct InstanceRing {
    id: u64,
    now: u64,
    draw_epoch: u64,
    slots: Vec<NoteInstance>,
    /// End, version and last-drawn epoch of a slot side by side: one cache line per push.
    meta: Vec<SlotMeta>,
    order: Vec<u32>,
    /// Naturals collected during a single packing pass; `finish` appends them after the sharps.
    tail: Vec<u32>,
    tail_mode: bool,
    expiry: BTreeMap<u64, Vec<u32>>,
    expiry_records: usize,
    /// Slots created this frame and last: sizes the expiry budget.
    created: [usize; 2],
    free: Vec<u32>,
    revision: u64,
    /// Every slot pushed, oldest first; `pushed_first` pushes came before `pushed[0]`. A pipeline
    /// that remembers how many pushes it has uploaded visits only the newer ones instead of
    /// comparing every slot ever allocated (a table that never shrinks) on every frame.
    pushed: Vec<u32>,
    pushed_first: u64,
}

/// Pushes kept beyond one per slot before the oldest half is dropped.
const PUSH_HISTORY: usize = 1 << 16;

impl Default for InstanceRing {
    fn default() -> Self {
        static ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self { id: ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed), now: 0, draw_epoch: 0, slots: Vec::new(),
            meta: Vec::new(), order: Vec::new(), tail: Vec::new(), tail_mode: false,
            expiry: BTreeMap::new(), expiry_records: 0, created: [0; 2], free: Vec::new(), revision: 0,
            pushed: Vec::new(), pushed_first: 0 }
    }
}

const EXPIRY_SHIFT: u32 = 14;

impl InstanceRing {
    pub fn id(&self) -> u64 { self.id }
    /// 0 = the slot is free or expired. Truncated to 32 bits (never 0): a reference is
    /// checked within seconds of being made, far fewer than 2^32 allocations later.
    pub fn version(&self, slot: u32) -> u32 {
        match self.meta.get(slot as usize) {
            Some(m) if m.end > self.now => (m.version as u32).max(1),
            _ => 0,
        }
    }
    pub fn len(&self) -> usize { self.order.len() }
    pub fn is_empty(&self) -> bool { self.order.is_empty() }
    pub fn iter(&self) -> impl Iterator<Item = &NoteInstance> {
        self.order.iter().map(|&slot| &self.slots[slot as usize])
    }
    /// How many pushes this ring has seen (see `pushed_since`).
    fn pushes(&self) -> u64 { self.pushed_first + self.pushed.len() as u64 }
    /// The slots pushed after the first `cursor` pushes, or `None` if that is older than the
    /// history kept (the caller then compares every slot).
    fn pushed_since(&self, cursor: u64) -> Option<&[u32]> {
        self.pushed.get(cursor.checked_sub(self.pushed_first)? as usize..)
    }
    pub fn begin(&mut self, now: u64) {
        if self.pushed.len() > self.slots.len() + PUSH_HISTORY {
            let cut = self.pushed.len() / 2;
            self.pushed.drain(..cut);
            self.pushed_first += cut as u64;
        }
        self.order.clear();
        self.tail.clear();
        self.tail_mode = false;
        self.now = now;
        self.draw_epoch = self.draw_epoch.wrapping_add(1);
        // Reclaim as fast as slots are made: a fixed 4096 let the backlog (and the hash
        // tables holding it) grow to millions at high note density, rehashing for 100+ ms.
        self.created = [0, self.created[0]];
        let mut budget = 4096.max(self.created[1].saturating_mul(2));
        // Expiry is bucketed (~16 ms): one Vec per distinct end time made every new
        // instance allocate. A bucket is reclaimed once all of it has passed.
        while budget > 0 {
            let Some(mut entry) = self.expiry.first_entry() else { break };
            let bucket_end = (*entry.key() + 1) << EXPIRY_SHIFT;
            if bucket_end > now { break; }
            let slot = entry.get_mut().pop().unwrap();
            if entry.get().is_empty() { entry.remove(); }
            self.expiry_records -= 1;
            budget -= 1;
            let m = self.meta[slot as usize];
            // 0 = already freed; later than this bucket = extended, a newer record covers it.
            if m.end == 0 || m.end > bucket_end { continue; }
            self.meta[slot as usize].end = 0;
            self.free.push(slot);
        }
        if self.expiry_records > (self.slots.len() - self.free.len()).max(4096) * 2 {
            let meta = &self.meta;
            let mut records = 0;
            self.expiry.retain(|&bucket, slots| {
                slots.retain(|&slot| { let end = meta[slot as usize].end; end != 0 && (end >> EXPIRY_SHIFT) == bucket });
                records += slots.len();
                !slots.is_empty()
            });
            self.expiry_records = records;
        }
    }
    /// Route following pushes to the naturals list (or back to the main one).
    pub fn route_naturals(&mut self, on: bool) { self.tail_mode = on; }
    /// End a single-pass pack: naturals go behind the sharps.
    pub fn finish(&mut self) { self.order.append(&mut self.tail); self.tail_mode = false; }
    /// A note stopped using the slot it saw at `version`: free it unless it was replaced.
    pub fn release(&mut self, slot: u32, version: u32) {
        if self.meta.get(slot as usize).is_some_and(|m| m.end != 0 && (m.version as u32).max(1) == version) {
            self.retire(slot);
        }
    }
    pub fn retire(&mut self, slot: u32) {
        if self.meta.get(slot as usize).is_none_or(|m| m.end == 0) { return; }
        self.meta[slot as usize].end = 0;
        self.free.push(slot);
    }
    /// Every push takes a fresh slot. Identical rectangles are not shared: row selection
    /// already drops a rectangle another one fully covers, so duplicates never get here.
    pub fn push(&mut self, note: NoteInstance, expiry: u64) -> u32 {
        static VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.revision = VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let meta = SlotMeta { end: expiry, version: self.revision, drawn: u64::MAX };
        let slot = if let Some(slot) = self.free.pop() {
            self.slots[slot as usize] = note;
            self.meta[slot as usize] = meta;
            slot
        } else {
            self.slots.push(note);
            self.meta.push(meta);
            self.slots.len() as u32 - 1
        };
        self.created[0] += 1;
        self.pushed.push(slot);
        self.expiry.entry(expiry >> EXPIRY_SHIFT).or_default().push(slot);
        self.expiry_records += 1;
        self.push_slot(slot);
        slot
    }
    pub fn push_slot(&mut self, slot: u32) {
        let m = &mut self.meta[slot as usize];
        if m.end > self.now && m.drawn != self.draw_epoch {
            if self.tail_mode { self.tail.push(slot); } else { self.order.push(slot); }
            m.drawn = self.draw_epoch;
        }
    }
    pub fn cap(&mut self, max: usize, _now: u64, piano: bool) {
        if max == 0 || self.order.len() <= max { return; }
        let want = self.order.len() - max;
        // Synthesia-style: shed sharps from the top of the screen first, then naturals.
        // Within each piano pass the draw list is newest-first, so a forward walk visits
        // the furthest-future start first. One walk collects the first `want` of each class
        // and stops once the sharps alone cover it. Nothing is remembered: the choice is
        // remade every frame, so a note shed at the top comes back as it scrolls down.
        let mut found: [Vec<usize>; 2] = Default::default();
        for pos in 0..self.order.len() {
            let note = &self.slots[self.order[pos] as usize];
            let class = !(piano && crate::is_black_key(note.key() as u8)) as usize;
            if found[class].len() < want {
                found[class].push(pos);
                if class == 0 && found[0].len() == want { break; }
            }
        }
        let mut left = want;
        for class in found {
            for pos in class.into_iter().take(left) {
                self.meta[self.order[pos] as usize].drawn = u64::MAX; // marks it shed
                left -= 1;
            }
            if left == 0 { break; }
        }
        let (meta, epoch) = (&self.meta, self.draw_epoch);
        self.order.retain(|&slot| meta[slot as usize].drawn == epoch);
    }
    pub fn from_ordered(notes: impl IntoIterator<Item = NoteInstance>) -> Self {
        let mut ring = Self::default();
        for note in notes { ring.push(note, u64::MAX); }
        ring
    }
}

impl std::ops::Index<usize> for InstanceRing {
    type Output = NoteInstance;
    fn index(&self, i: usize) -> &Self::Output { &self.slots[self.order[i] as usize] }
}
impl PartialEq for InstanceRing {
    fn eq(&self, other: &Self) -> bool { self.iter().eq(other.iter()) }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
pub struct KeyPosition {
    pub left: f32,
    pub right: f32,
    /// The rows (see `Film::lit_base`) from which to which its note on the playhead shows (strips in Parallax).
    pub lit_from: f32,
    pub lit_to: f32,
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable, Debug)]
struct GlobalsUniform {
    height_time: f32,
    win_width: f32,
    win_height: f32,
    direction_sign: f32,
    flat_mode: u32,
    /// Instances drawn this frame (for per-instance depth).
    instance_count: u32,
    now_us: [u32; 2],
    /// Seconds added to every note's start: negative song time (export lead-in).
    time_shift: f32,
    horizontal: u32,
    playhead: f32,
    brightness: f32,
    depth_base: f32,
    depth_scale: f32,
    perspective_far: f32,
    perspective_near: f32,
    block_height: f32,
    row_mode: u32,
    row_phase: f32,
    /// Microseconds per pixel row along time.
    row_us: f32,
}

/// How one layer of notes maps to the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoteView {
    /// Seconds the time axis spans.
    pub height_time: f32,
    /// Song time at the time axis origin.
    pub now_us: u64,
    /// Seconds added to every start (negative song time).
    pub time_shift: f32,
    /// Vertical: +1 rise, -1 fall. Horizontal: +1 origin at the right, -1 at the left.
    pub direction_sign: f32,
    /// 0 shaded, 1 flat, 2 Piano From Above.
    pub flat_mode: u32,
    /// The time axis runs across the screen, the keys up it (low pitch at the bottom).
    pub horizontal: bool,
    /// Fraction of the time axis where notes light up and the past fades; < 0 = none.
    pub playhead: f32,
    /// Colour multiplier, 1.0 = unchanged.
    pub brightness: f32,
    /// [base, scale]: this draw's depth range inside 0..1 (lower is nearer).
    pub depth: [f32; 2],
    /// Perspective (vertical only): the far edge's width as a fraction of the screen's; 0 = off.
    pub perspective_far: f32,
    /// Perspective: depth at the keyboard line (see `crate::Perspective`; below 1 counts as 1).
    pub perspective_near: f32,
    /// Blocks view: notes stand this high off the perspective plane (see `crate::Perspective::lift`); 0 = flat.
    pub block_height: f32,
    /// Flat views: 0 = exact extents, 1 = whole pixel rows (a whole note at least one), 2 = whole rows
    /// exactly as Piano From Above (a whole note under half a row is not drawn). See the note shader.
    pub row_mode: u32,
}

impl NoteView {
    pub fn vertical(height_time: f32, now_us: u64, direction_sign: f32, flat_mode: u32) -> Self {
        Self { height_time, now_us, time_shift: 0.0, direction_sign, flat_mode, horizontal: false,
            playhead: -1.0, brightness: 1.0, depth: [0.0, 1.0], perspective_far: 0.0, perspective_near: 0.0, block_height: 0.0, row_mode: 1 }
    }

    fn globals(&self, win_width: f32, win_height: f32) -> GlobalsUniform {
        GlobalsUniform {
            height_time: self.height_time.max(1e-6), win_width, win_height, direction_sign: self.direction_sign,
            flat_mode: self.flat_mode, instance_count: 0, // set in `upload`
            now_us: [self.now_us as u32, (self.now_us >> 32) as u32], time_shift: self.time_shift,
            horizontal: self.horizontal as u32, playhead: self.playhead, brightness: self.brightness,
            depth_base: self.depth[0], depth_scale: self.depth[1], perspective_far: self.perspective_far, perspective_near: self.perspective_near,
            block_height: self.block_height, row_mode: self.row_mode, row_phase: self.row_phase(win_width, win_height), row_us: self.row_us(win_width, win_height) as f32,
        }
    }

    fn row_us(&self, win_width: f32, win_height: f32) -> f64 {
        self.height_time.max(1e-6) as f64 * 1e6 / (if self.horizontal { win_width } else { win_height }).max(1.0) as f64
    }

    /// Rows sit on a grid fixed in song time; it falls this fraction of a row before now.
    fn row_phase(&self, win_width: f32, win_height: f32) -> f32 {
        ((self.now_us as f64 - self.time_shift as f64 * 1e6) / self.row_us(win_width, win_height)).rem_euclid(1.0) as f32
    }
}

/// One layer to draw: its notes and how they map to the screen.
#[derive(Clone)]
pub struct LayerDraw {
    pub instances: Arc<InstanceRing>,
    pub view: NoteView,
}

/// Depth buffer bits requested from eframe (see `NativeOptions::depth_buffer`), and
/// the matching format. Notes use depth so covered pixels are skipped (early-z).
pub const DEPTH_BITS: u8 = 32;
pub(crate) const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// A view of a painted strip (see `strip`): its rows from `row` on, scrolled rather than drawn anew.
#[derive(Clone)]
pub struct Film {
    /// Which strip: another one shares no rows with it.
    pub strip: u64,
    /// The rows in hand, in order.
    pub rows: Vec<Arc<crate::strip::Rows>>,
    /// The row at the keyboard line.
    pub row: u64,
    /// The GPU keeps this many rows, row `r` at `r % ring`; those up to `end` don't overwrite any in use.
    pub ring: usize,
    pub end: u64,
    /// Strip rows per pixel: 1, unless a strip for another note speed or window stands in.
    pub scale: f32,
    /// Pixels before the first row (Parallax at the start of a song).
    pub lead: u32,
    /// For each key, the rows from which to which its note on the playhead shows (Parallax); empty: no playhead.
    pub lit: Vec<(u64, u64)>,
    /// The lowest and highest key to draw.
    pub keys: (u8, u8),
}

impl Film {
    fn lit_base(&self) -> u64 { self.row & !0xF_FFFF }
}

pub struct NotesCallback {
    viewport: egui::Rect,
    target_format: wgpu::TextureFormat,
    /// Which of this frame's layers: each has its own GPU buffers.
    layer: usize,
    instances: Arc<InstanceRing>,
    /// Drawn instead of `instances`.
    film: Option<Film>,
    key_positions: [KeyPosition; 256],
    view: NoteView,
}

impl NotesCallback {
    pub fn film(viewport: egui::Rect, target_format: wgpu::TextureFormat, layer: usize, film: Film, key_positions: [KeyPosition; 256], view: NoteView) -> egui::PaintCallback {
        Callback::new_paint_callback(viewport, Self { viewport, target_format, layer, instances: Arc::default(), film: Some(film), key_positions, view })
    }

    pub fn new(
        viewport: egui::Rect,
        target_format: wgpu::TextureFormat,
        layer: usize,
        instances: Arc<InstanceRing>,
        key_positions: [KeyPosition; 256],
        view: NoteView,
    ) -> egui::PaintCallback {
        Callback::new_paint_callback(viewport, Self { viewport, target_format, layer, instances, film: None, key_positions, view })
    }
}

/// One compiled pipeline's buffer sets, one per layer (see `NotesCallback::layer`), and what they are written through.
/// `encoder`: this frame's copies, submitted on their own: egui's is thrown away when the window has no picture to draw
/// on (minimised, or just resized), and what the layers take for sent would never arrive.
struct NotePipelines { layers: Vec<NotePipeline>, belt: wgpu::util::StagingBelt, encoder: Option<wgpu::CommandEncoder> }

/// A frame's small writes go out as copies from one buffer: DirectX makes a new one for every `Queue::write_buffer`,
/// 4 us each, and Parallax draws 64 layers.
struct Writer<'a> { belt: &'a mut wgpu::util::StagingBelt, encoder: &'a mut wgpu::CommandEncoder, device: &'a wgpu::Device }

impl Writer<'_> {
    /// Writes `bytes` to `buffer` unless it holds them already (`held`).
    fn write(&mut self, buffer: &wgpu::Buffer, held: &mut Vec<u8>, bytes: &[u8]) {
        if held == bytes { return; }
        self.belt.write_buffer(self.encoder, buffer, 0, wgpu::BufferSize::new(bytes.len() as u64).unwrap(), self.device).copy_from_slice(bytes);
        held.clear();
        held.extend_from_slice(bytes);
    }
}

fn belt() -> wgpu::util::StagingBelt { wgpu::util::StagingBelt::new(1 << 18) }

impl CallbackTrait for NotesCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        screen: &ScreenDescriptor,
        _encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let started = Instant::now();
        let viewport_px = ViewportInPixels::from_points(
            &self.viewport,
            screen.pixels_per_point,
            screen.size_in_pixels,
        );

        let win_width = viewport_px.width_px.max(1) as f32;
        let win_height = viewport_px.height_px.max(1) as f32;

        let globals = self.view.globals(win_width, win_height);

        let NotePipelines { layers, belt, encoder } = resources
            .entry::<NotePipelines>()
            .or_insert_with(|| NotePipelines { layers: vec![NotePipeline::new(device, self.target_format)], belt: belt(), encoder: None });
        let encoder = encoder.get_or_insert_with(|| {
            belt.recall(); // (the last frame's)
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("notes.writes") })
        });
        let to = &mut Writer { belt, encoder, device };
        if layers[0].target_format != self.target_format {
            layers.clear();
            layers.push(NotePipeline::new(device, self.target_format));
        }
        while layers.len() <= self.layer { let next = layers[0].sibling(device); layers.push(next); }
        let origin = [viewport_px.left_px as f32, viewport_px.top_px as f32];
        match &self.film {
            Some(film) => layers[self.layer].upload_film(device, queue, to, film, &self.key_positions, &globals, origin),
            None => layers[self.layer].upload(device, queue, to, &self.instances, &self.key_positions, globals, origin),
        }

        PREPARE_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        Vec::new()
    }

    fn finish_prepare(&self, _device: &wgpu::Device, queue: &wgpu::Queue, _encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources) -> Vec<wgpu::CommandBuffer>
    {
        // (after every layer's `prepare`; more than once does nothing)
        if let Some(NotePipelines { belt, encoder, .. }) = resources.get_mut() {
            if let Some(encoder) = encoder.take() {
                belt.finish();
                queue.submit([encoder.finish()]);
            }
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        let started = Instant::now();
        let Some(pipeline) = resources.get::<NotePipelines>().and_then(|p| p.layers.get(self.layer)) else {
            return;
        };
        if !no_draw() {
            pipeline.draw(render_pass);
        }
        PAINT_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

struct NotePipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    instance_buffer: wgpu::Buffer,
    instance_capacity: usize,
    /// Instances uploaded this frame (may be fewer than requested, see `upload`).
    instance_count: u32,
    /// Vertices per instance: 6 (a quad), or 30 for a block's pieces (see the note shader).
    vertices: u32,
    uploaded: Option<Weak<InstanceRing>>,
    versions: Vec<u64>,
    /// The ring (0 = none) and how many of its pushes `versions` is up to date through.
    ring_id: u64,
    cursor: u64,
    order: Vec<u32>,
    order_buffer: wgpu::Buffer,
    order_capacity: usize,
    relative: bool,
    key_buffer: wgpu::Buffer,
    globals_buffer: wgpu::Buffer,
    target_format: wgpu::TextureFormat,
    /// Flat views draw from a colour grid instead (see `GridState`), made on first use. `grid_off`:
    /// never (the reference pipeline, or the grid failed to build here).
    grid: Option<Box<GridState>>,
    /// The grid's compiled pipeline, one for all layers: compiling it for each of 64 took 0.8 s.
    grid_pipeline: Arc<OnceLock<wgpu::RenderPipeline>>,
    grid_off: bool,
    /// What the key and globals buffers hold.
    held: [Vec<u8>; 2],
    use_grid: bool,
}

/// The instance buffer's usage: storage only where the shader reads it as storage.
fn instance_usage(relative: bool) -> wgpu::BufferUsages {
    let usage = wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST;
    if relative { usage } else { usage | wgpu::BufferUsages::STORAGE }
}

/// How the note shader gets its notes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum NoteInput {
    /// A storage buffer of slots, indexed through a per-instance slot vertex buffer (the default).
    Slots,
    /// Notes in draw order as per-instance vertex data: for GPUs without storage buffers in vertex
    /// shaders (e.g. Intel HD 4000, OpenGL 4.0 only on Windows). Re-uploads every note each change.
    Vertex,
    /// The previous shader's vertex layout (`RenderBenchmark`'s pixel comparison).
    Reference,
}

impl NotePipeline {
    /// The storage-buffer pipeline, or the vertex-input fallback where the device rejects it
    /// (or `KIM_VERTEX_NOTES` is set, to try the fallback anywhere).
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        if std::env::var_os("KIM_VERTEX_NOTES").is_none() {
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            let pipeline = Self::with_input(device, target_format, NoteInput::Slots);
            match pollster_block_on(device.pop_error_scope()) {
                None => return pipeline,
                Some(e) => eprintln!("notes: storage buffers unsupported, using vertex input ({e})"),
            }
        }
        Self::with_input(device, target_format, NoteInput::Vertex)
    }

    fn with_input(device: &wgpu::Device, target_format: wgpu::TextureFormat, input: NoteInput) -> Self {
        let source = include_str!("../shaders/notes.wgsl").replace("\r\n", "\n");
        if input != NoteInput::Vertex { return Self::with_shader(device, target_format, &source, input); }
        let mut source = source;
        for (from, to) in [
            ("@group(0) @binding(2)\nvar<storage, read> instances: array<NoteInstance>;\n", ""),
            ("    @location(0) slot: u32,", "    @location(0) start_us: vec2<u32>,\n    @location(1) length: f32,\n    @location(2) key_color: u32,"),
            ("    let note = instances[input.slot];", "    let note = NoteInstance(input.start_us, input.length, input.key_color);"),
        ] {
            assert!(source.contains(from), "notes.wgsl changed: {from}");
            source = source.replace(from, to);
        }
        Self::with_shader(device, target_format, &source, NoteInput::Vertex)
    }

    fn with_shader(device: &wgpu::Device, target_format: wgpu::TextureFormat, source: &str, input: NoteInput) -> Self {
        let relative = input != NoteInput::Slots;
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("notes.bind_group_layout"),
            entries: &{ let mut entries = vec![
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ];
            if !relative { entries.push(wgpu::BindGroupLayoutEntry {
                binding: 2, visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false, min_binding_size: None }, count: None,
            }); }
            entries
            },
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("notes.shader"),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(source)),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("notes.pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("notes.pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_notes"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: if relative { mem::size_of::<NoteInstance>() as u64 } else { 4 },
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &match input {
                    NoteInput::Reference => vec![
                        wgpu::VertexAttribute { offset: 0, shader_location: 0, format: wgpu::VertexFormat::Float32x2 },
                        wgpu::VertexAttribute { offset: 8, shader_location: 1, format: wgpu::VertexFormat::Uint32 },
                        wgpu::VertexAttribute { offset: 12, shader_location: 2, format: wgpu::VertexFormat::Uint32 },
                    ],
                    NoteInput::Vertex => vec![
                        wgpu::VertexAttribute { offset: 0, shader_location: 0, format: wgpu::VertexFormat::Uint32x2 },
                        wgpu::VertexAttribute { offset: 8, shader_location: 1, format: wgpu::VertexFormat::Float32 },
                        wgpu::VertexAttribute { offset: 12, shader_location: 2, format: wgpu::VertexFormat::Uint32 },
                    ],
                    NoteInput::Slots => vec![
                        wgpu::VertexAttribute { offset: 0, shader_location: 0, format: wgpu::VertexFormat::Uint32 },
                    ] },
                }],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_notes"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None, // notes are opaque
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            // Instances come front to back (newest first) with increasing depth, so the
            // GPU rejects covered pixels before shading them. Dense, overlapping notes
            // would otherwise be filled many times over.
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: true,
                depth_compare: wgpu::CompareFunction::Less,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let mut notes = Self::from_pipeline(device, pipeline, relative, target_format);
        notes.grid_off = input == NoteInput::Reference;
        notes
    }

    /// Another buffer set drawing with the same compiled pipeline (no shader compile).
    fn sibling(&self, device: &wgpu::Device) -> Self {
        Self { grid_off: self.grid_off, grid_pipeline: self.grid_pipeline.clone(), ..Self::from_pipeline(device, self.pipeline.clone(), self.relative, self.target_format) }
    }

    fn from_pipeline(device: &wgpu::Device, pipeline: wgpu::RenderPipeline, relative: bool, target_format: wgpu::TextureFormat) -> Self {
        let bind_group_layout = pipeline.get_bind_group_layout(0);
        let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("notes.instances"),
            size: 256,
            usage: instance_usage(relative),
            mapped_at_creation: false,
        });

        let order_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("notes.order"), size: 256,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false,
        });

        let key_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("notes.keys"),
            size: (std::mem::size_of::<KeyPosition>() * 256) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let globals_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("notes.globals"),
            size: std::mem::size_of::<GlobalsUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("notes.bind_group"),
            layout: &bind_group_layout,
            entries: &{ let mut entries = vec![
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: key_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: globals_buffer.as_entire_binding(),
                },
            ];
            if !relative { entries.push(wgpu::BindGroupEntry { binding: 2, resource: instance_buffer.as_entire_binding() }); }
            entries
            },
        });

        Self {
            pipeline,
            bind_group,
            instance_buffer,
            instance_capacity: 16,
            instance_count: 0,
            vertices: 6,
            uploaded: None,
            versions: Vec::new(), ring_id: 0, cursor: 0, order: Vec::new(), order_buffer, order_capacity: 64, relative,
            key_buffer,
            globals_buffer,
            target_format,
            grid: None, grid_pipeline: Arc::default(), grid_off: false, held: Default::default(), use_grid: false,
        }
    }

    fn upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        to: &mut Writer,
        data: &Arc<InstanceRing>,
        keys: &[KeyPosition; 256],
        mut globals: GlobalsUniform,
        // The viewport's top-left in framebuffer pixels (the grid pass reads pixel positions).
        origin: [f32; 2],
    ) {
        self.use_grid = !self.grid_off && self.upload_grid(device, queue, to, data, keys, &globals, origin);
        if self.use_grid { return; }
        let limit = if self.relative { device.limits().max_buffer_size }
            else { device.limits().max_buffer_size.min(device.limits().max_storage_buffer_binding_size as u64) };
        let max = (limit / mem::size_of::<NoteInstance>() as u64).min(u32::MAX as u64) as usize;
        let needed = if self.relative { data.len() } else { data.slots.len() }.min(max);
        if needed > self.instance_capacity { self.grow_instances(device, needed, max); }
        if data.len() > self.order_capacity {
            self.order_capacity = data.len().next_power_of_two();
            self.order_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("notes.order.grow"), size: (self.order_capacity * 4) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false,
            });
            self.order.clear();
        }
        let source = Arc::downgrade(data);
        if !self.uploaded.as_ref().is_some_and(|old| Weak::ptr_eq(old, &source)) {
            if self.relative {
                let notes: Vec<_> = data.iter().take(max).copied().collect();
                queue.write_buffer(&self.instance_buffer, 0, bytemuck::cast_slice(&notes));
                self.instance_count = notes.len() as u32;
            } else {
                let t_slots = Instant::now();
                // Only slots pushed since the last upload can differ, so visit just those; a new
                // ring, a regrown buffer or a gap in the history compares every slot instead.
                let pushed = if self.ring_id == data.id() && self.versions.len() <= needed { data.pushed_since(self.cursor) } else { None };
                self.versions.resize(needed, 0);
                let differs = |s: usize| self.versions[s] != data.meta[s].version;
                let mut changed: Vec<u32> = match pushed {
                    Some(pushed) => pushed.iter().copied().filter(|&s| (s as usize) < needed && differs(s as usize)).collect(),
                    None => (0..needed).filter(|&s| differs(s)).map(|s| s as u32).collect(),
                };
                changed.sort_unstable();
                changed.dedup();
                // Reused slots are scattered. All that changed goes out as one buffer, and the GPU copies each run to
                // its place: a `write_buffer` per run cost DirectX 4 us each, ~85 a frame.
                let (mut packed, mut runs) = (Vec::new(), Vec::new());
                let mut k = 0;
                while k < changed.len() {
                    let first = changed[k] as usize;
                    let mut end = first + 1;
                    k += 1;
                    // Runs separated by up to 64 unchanged slots are one (the gap is rewritten with what is there).
                    while k < changed.len() && (changed[k] as usize) < end + 64 { end = changed[k] as usize + 1; k += 1; }
                    for s in first..end { self.versions[s] = data.meta[s].version; }
                    runs.push((packed.len(), first, end - first));
                    packed.extend_from_slice(&data.slots[first..end]);
                }
                if !runs.is_empty() {
                    let bytes = |notes: usize| (notes * mem::size_of::<NoteInstance>()) as u64;
                    let from = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("notes.changed"), size: bytes(packed.len()), usage: wgpu::BufferUsages::COPY_SRC, mapped_at_creation: true,
                    });
                    from.slice(..).get_mapped_range_mut().copy_from_slice(bytemuck::cast_slice(&packed));
                    from.unmap();
                    for (at, first, len) in runs { to.encoder.copy_buffer_to_buffer(&from, bytes(at), &self.instance_buffer, bytes(first), bytes(len)); }
                    UPLOAD[2].fetch_add(1, Ordering::Relaxed);
                    UPLOAD[3].fetch_add(bytes(packed.len()), Ordering::Relaxed);
                }
                (self.ring_id, self.cursor) = (data.id(), data.pushes());
                UPLOAD[0].fetch_add(t_slots.elapsed().as_nanos() as u64, Ordering::Relaxed);
                let t_order = Instant::now();
                let order: Vec<_> = data.order.iter().copied().filter(|&slot| (slot as usize) < needed).collect();
                if self.order != order {
                    let first = self.order.iter().zip(&order).take_while(|(a,b)| a == b).count();
                    if first < order.len() {
                        queue.write_buffer(&self.order_buffer, (first * 4) as u64, bytemuck::cast_slice(&order[first..]));
                        UPLOAD[2].fetch_add(1, Ordering::Relaxed);
                        UPLOAD[3].fetch_add(((order.len() - first) * 4) as u64, Ordering::Relaxed);
                    }
                    self.order = order;
                }
                UPLOAD[1].fetch_add(t_order.elapsed().as_nanos() as u64, Ordering::Relaxed);
                self.instance_count = self.order.len() as u32;
            }
            self.uploaded = Some(source);
        }
        globals.instance_count = self.instance_count;
        self.vertices = if globals.block_height > 0.0 { 30 } else { 6 };
        to.write(&self.key_buffer, &mut self.held[0], bytemuck::cast_slice(&keys[..]));
        to.write(&self.globals_buffer, &mut self.held[1], bytemuck::bytes_of(&globals));
    }

    fn grow_instances(&mut self, device: &wgpu::Device, needed: usize, max: usize) {
        let capacity = needed.next_power_of_two().min(max);
        let new_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("notes.instances.grow"),
            size: (capacity * std::mem::size_of::<NoteInstance>()) as u64,
            usage: instance_usage(self.relative),
            mapped_at_creation: false,
        });
        self.instance_buffer = new_buffer;
        self.instance_capacity = capacity;
        self.uploaded = None;
        self.versions.clear();
        self.ring_id = 0;
        if !self.relative {
            self.bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("notes.bind_group.grow"), layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: self.key_buffer.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: self.globals_buffer.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: self.instance_buffer.as_entire_binding() },
                ],
            });
        }
    }

    /// The colour grid where it can draw this view (see `GridState`); false: draw instances.
    fn upload_grid(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, to: &mut Writer, data: &Arc<InstanceRing>, keys: &[KeyPosition; 256],
        globals: &GlobalsUniform, origin: [f32; 2]) -> bool
    {
        let flat = (globals.perspective_far <= 0.0 || globals.horizontal != 0) && globals.block_height <= 0.0 && globals.playhead < 0.0;
        if !flat || no_grid() || !self.make_grid(device) { return false; }
        let grid = self.grid.as_mut().unwrap();
        if !grid.upload(device, queue, to, data, keys, globals, origin, &self.key_buffer, &self.globals_buffer) { return false; }
        to.write(&self.key_buffer, &mut self.held[0], bytemuck::cast_slice(&keys[..]));
        to.write(&self.globals_buffer, &mut self.held[1], bytemuck::bytes_of(globals));
        true
    }

    /// Makes the colour grid's pipeline if there is none yet; false: this device can't run it.
    fn make_grid(&mut self, device: &wgpu::Device) -> bool {
        if self.grid.is_none() && !self.grid_off {
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            let grid = GridState::new(device, self.grid_pipeline.get_or_init(|| GridState::pipeline(device, self.target_format)).clone());
            match pollster_block_on(device.pop_error_scope()) {
                None => self.grid = Some(Box::new(grid)),
                Some(e) => {
                    eprintln!("notes: colour grid unsupported, drawing instances ({e})");
                    self.grid_off = true;
                    GRID_FAILED.store(true, Ordering::Relaxed);
                }
            }
        }
        self.grid.is_some()
    }

    fn upload_film(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, to: &mut Writer, film: &Film, keys: &[KeyPosition; 256], globals: &GlobalsUniform, origin: [f32; 2]) {
        self.use_grid = true;
        if !self.make_grid(device) { return; }
        // (the grid shader doesn't read the time, which changes every frame)
        let globals = GlobalsUniform { now_us: [0; 2], time_shift: 0.0, row_phase: 0.0, ..*globals };
        self.grid.as_mut().unwrap().upload_film(device, queue, to, film, keys, &globals, origin, &self.key_buffer, &self.globals_buffer);
        let mut keys = *keys;
        // (from a row that seldom changes, so neither do these)
        for (k, &(from, to)) in keys.iter_mut().zip(&film.lit) { [k.lit_from, k.lit_to] = [from, to].map(|r| (r as i64 - film.lit_base() as i64) as f32); }
        to.write(&self.key_buffer, &mut self.held[0], bytemuck::cast_slice(&keys[..]));
        to.write(&self.globals_buffer, &mut self.held[1], bytemuck::bytes_of(&globals));
    }

    fn draw(&self, render_pass: &mut wgpu::RenderPass<'static>) {
        if self.use_grid {
            if let Some(grid) = &self.grid { grid.draw(render_pass); }
            return;
        }
        if self.instance_count == 0 {
            return;
        }
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, &self.bind_group, &[]);
        let slice = if self.relative { self.instance_buffer.slice(..) } else { self.order_buffer.slice(..) };
        let slice_static: wgpu::BufferSlice<'static> = unsafe { mem::transmute(slice) };
        render_pass.set_vertex_buffer(0, slice_static);
        render_pass.draw(0..self.vertices, 0..self.instance_count);
    }
}

const ALL: wgpu::Backends = wgpu::Backends::PRIMARY.union(wgpu::Backends::GL);

/// Small resources share blocks of 16 MB: wgpu's own 256 MB ones cost DirectX 270 MB of memory, and no speed is lost.
pub const MEMORY: wgpu::MemoryHints = wgpu::MemoryHints::Manual { suballocated_device_memory_block_size: 16 << 20..64 << 20 };

/// The graphics systems to choose a GPU from: only the one wanted if it has a real GPU (`WARP`, Windows' CPU
/// renderer, is always there with DirectX), as every other one started costs time and memory; else all of them.
fn pick(wanted: wgpu::Backends, has_gpu: impl Fn(wgpu::Backends) -> bool) -> wgpu::Backends { if has_gpu(wanted) { wanted } else { ALL } }

/// Whether `backends` has a real GPU. DirectX's are never let go of: released, NVIDIA's driver (32.0.16.2147) waits
/// 10 s for its idle-priority threads to end, then frees what they read. With the CPU busy they run later than that,
/// and crash. A process has one device per GPU, so with one use of it left no other use's end releases it.
fn has_gpu(backends: wgpu::Backends) -> bool {
    let mut gpus = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends, ..Default::default() }).enumerate_adapters(backends);
    gpus.retain(|a| a.get_info().device_type != wgpu::DeviceType::Cpu);
    let any = !gpus.is_empty();
    if backends == wgpu::Backends::DX12 { mem::forget(gpus); }
    any
}

/// `pick`ed once, for the window and what draws beside it (video export). `WGPU_BACKEND` overrides it.
/// Call it before any other use of the GPU (see `has_gpu`).
pub fn backends(graphics: crate::settings::Graphics) -> wgpu::Backends {
    static PICKED: OnceLock<wgpu::Backends> = OnceLock::new();
    *PICKED.get_or_init(|| {
        let wanted = match graphics {
            crate::settings::Graphics::DirectX12 => wgpu::Backends::DX12,
            crate::settings::Graphics::Vulkan => wgpu::Backends::VULKAN,
        };
        // (KIM_ADAPTER may name one of any system)
        let any = !cfg!(windows) || std::env::var_os("KIM_ADAPTER").is_some();
        let given = wgpu::Backends::from_env().or(any.then_some(ALL));
        let picked = given.unwrap_or_else(|| pick(wanted, has_gpu));
        // DirectX is held on to however it was picked (`pick` asks only for the one wanted).
        if cfg!(windows) && picked.contains(wgpu::Backends::DX12) && (given.is_some() || picked != wanted) { has_gpu(wgpu::Backends::DX12); }
        picked
    })
}

/// `KIM_NO_GRID`: draw flat views as instances too (see `GridState`).
pub fn no_grid() -> bool { static F: OnceLock<bool> = OnceLock::new(); *F.get_or_init(|| std::env::var_os("KIM_NO_GRID").is_some()) }

/// The colour grid failed to build on this device: flat views draw instances.
static GRID_FAILED: AtomicBool = AtomicBool::new(false);

/// Rows to keep on the GPU for a strip in a view `rows` by `cols` pixels, or `None` where the grid
/// can't draw it (see `GridState::upload`). There is always room past the view for a painter's step.
pub fn film_ring(device: &wgpu::Device, keys: &[KeyPosition; 256], rows: usize, cols: usize) -> Option<usize> {
    let ring = (device.limits().max_texture_dimension_2d as usize).min(8192);
    let fits = !no_grid() && !GRID_FAILED.load(Ordering::Relaxed) && rows > 0 && cols > 0 && rows + 1024 <= ring && cols <= ring;
    (fits && grid_columns(keys, cols, &mut Vec::new())).then_some(ring)
}

/// What the grid shader reads besides the notes' globals (`GridInfo` in grid.wgsl).
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GridInfo {
    /// The viewport's top-left in framebuffer pixels.
    origin: [f32; 2],
    /// The texture row at the keyboard line, how many rows from there on are painted, and the rows the
    /// texture holds (it wraps around).
    first: u32,
    painted: u32,
    ring: u32,
    /// Texture rows per pixel.
    scale: f32,
    /// Pixels before the first row.
    lead: f32,
    /// The first row, from the row that `KeyPosition::lit_from` counts from.
    lit_row: f32,
    /// The part of the view across the keys to draw.
    span: [f32; 2],
    _pad2: [f32; 2],
}

/// Flat views without a playhead, drawn from a colour grid: the CPU finds the note in front on each
/// key at each pixel row along time (as the instances' depth test would) and writes its colour and how
/// far the row is from its ends into a rows x 128 texture; one full-screen pass shades every pixel
/// from it. GPU work is fixed by the window size instead of the note count, and the pass only fetches
/// texels (no sampling or storage buffers, so the Intel HD 4000 can run it).
struct GridState {
    pipeline: wgpu::RenderPipeline,
    info: wgpu::Buffer,
    info_held: Vec<u8>,
    /// Rows, columns along the keys, the grid and column textures, and their bind group.
    textures: Option<(u32, u32, wgpu::Texture, wgpu::Texture, wgpu::BindGroup)>,
    texels: Vec<[u8; 4]>,
    keys: Vec<KeyCells>,
    columns: Vec<[u8; 4]>,
    /// What the column texture holds: columns and the key positions' bits.
    columns_of: Option<(u32, Vec<u32>)>,
    painted: bool,
    /// The notes and view (globals' bytes) the grid was last painted from.
    painted_from: Option<(Weak<InstanceRing>, Vec<u8>)>,
    /// The strip whose rows the grid texture holds, up to which row.
    film: Option<(u64, u64)>,
}

impl GridState {
    fn pipeline(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
        let notes = include_str!("../shaders/notes.wgsl").replace("\r\n", "\n");
        // Key positions and globals, exactly as the note shader declares them.
        let head = &notes[..notes.find("struct NoteInstance").expect("notes.wgsl changed")];
        let source = format!("{head}{}", include_str!("../shaders/grid.wgsl").replace("\r\n", "\n"));
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("grid.shader"), source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let uniform = |binding| wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None }, count: None };
        let texture = |binding| wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Uint, view_dimension: wgpu::TextureViewDimension::D2, multisampled: false }, count: None };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("grid.bind_group_layout"), entries: &[uniform(0), uniform(1), uniform(2), texture(3), texture(4)],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("grid.pipeline_layout"), bind_group_layouts: &[&layout], push_constant_ranges: &[],
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("grid.pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs_grid"), buffers: &[], compilation_options: Default::default() },
            fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some("fs_grid"),
                targets: &[Some(wgpu::ColorTargetState { format: target_format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
                compilation_options: Default::default() }),
            primitive: wgpu::PrimitiveState::default(),
            // One depth for the whole layer, inside its range: layers order as their instances would.
            depth_stencil: Some(wgpu::DepthStencilState { format: DEPTH_FORMAT, depth_write_enabled: true,
                depth_compare: wgpu::CompareFunction::Less, stencil: Default::default(), bias: Default::default() }),
            multisample: Default::default(),
            multiview: None,
            cache: None,
        })
    }

    fn new(device: &wgpu::Device, pipeline: wgpu::RenderPipeline) -> Self {
        let info = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("grid.info"), size: mem::size_of::<GridInfo>() as u64, usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false,
        });
        Self { pipeline, info, info_held: Vec::new(), textures: None, texels: Vec::new(), keys: Vec::new(), columns: Vec::new(), columns_of: None, painted: false, painted_from: None, film: None }
    }

    /// False if the grid can't draw this view: a column under two naturals or two sharps, or a
    /// window larger than a texture.
    #[allow(clippy::too_many_arguments)]
    fn upload(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, to: &mut Writer, data: &Arc<InstanceRing>, keys: &[KeyPosition; 256],
        globals: &GlobalsUniform, origin: [f32; 2], key_buffer: &wgpu::Buffer, globals_buffer: &wgpu::Buffer) -> bool
    {
        let horizontal = globals.horizontal != 0;
        let (rows, cols) = if horizontal { (globals.win_width, globals.win_height) } else { (globals.win_height, globals.win_width) };
        let (rows, cols) = (rows as u32, cols as u32);
        let max = device.limits().max_texture_dimension_2d;
        if rows == 0 || cols == 0 || rows > max || cols > max { return false; }
        if !self.fit(device, queue, rows, cols, crate::KEYS as u32, keys, key_buffer, globals_buffer) { return false; }
        let info = GridInfo { origin, first: 0, painted: rows, ring: rows, scale: 1.0, lead: 0.0, lit_row: 0.0, span: [0.0, 1.0], _pad2: [0.0; 2] };
        to.write(&self.info, &mut self.info_held, bytemuck::bytes_of(&info));
        self.film = None;
        // The same notes in the same view (paused): the grid already holds them.
        let view = bytemuck::bytes_of(globals).to_vec();
        if self.painted_from.as_ref().is_some_and(|(ring, v)| Weak::ptr_eq(ring, &Arc::downgrade(data)) && *v == view) { return true; }
        let t = Instant::now();
        self.painted = paint_grid(data, globals, rows as usize, &mut self.texels, &mut self.keys);
        self.painted_from = Some((Arc::downgrade(data), view));
        UPLOAD[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if self.painted {
            write_texels(queue, &self.textures.as_ref().unwrap().2, 0, &self.texels, 0, rows, rows, crate::KEYS as u32);
            UPLOAD[2].fetch_add(1, Ordering::Relaxed);
            UPLOAD[3].fetch_add(self.texels.len() as u64 * 4, Ordering::Relaxed);
        }
        true
    }

    /// Adds the strip's new rows to the ring and points the view at `film.row`.
    #[allow(clippy::too_many_arguments)]
    fn upload_film(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, to: &mut Writer, film: &Film, keys: &[KeyPosition; 256],
        globals: &GlobalsUniform, origin: [f32; 2], key_buffer: &wgpu::Buffer, globals_buffer: &wgpu::Buffer)
    {
        let (rows, cols) = if globals.horizontal != 0 { (globals.win_width, globals.win_height) } else { (globals.win_height, globals.win_width) };
        self.painted = false;
        let Some(height) = film.rows.first().map(|r| (r.texels.len() / r.count) as u32) else { return };
        if !self.fit(device, queue, film.ring as u32, cols as u32, height, keys, key_buffer, globals_buffer) { return; }
        self.painted_from = None;
        let ring = film.ring as u64;
        let mut end = self.film.filter(|f| f.0 == film.strip).map_or(0, |f| f.1);
        // A new strip brings seconds of rows at once: what the view needs now, the rest over some frames.
        let (needed, mut spare) = (film.row + (rows * film.scale).ceil() as u64, 1024);
        let held = end;
        for piece in film.rows.iter().filter(|r| r.first >= held) {
            if piece.end() > film.end || piece.first >= needed && spare < piece.count { break; }
            if piece.first >= needed { spare -= piece.count; }
            let mut done = 0;
            while done < piece.count {
                let at = ((piece.first + done as u64) % ring) as usize;
                let n = (piece.count - done).min(film.ring - at);
                write_texels(queue, &self.textures.as_ref().unwrap().2, at as u32, &piece.texels, done, piece.count as u32, n as u32, height);
                UPLOAD[2].fetch_add(1, Ordering::Relaxed);
                UPLOAD[3].fetch_add((n * height as usize * 4) as u64, Ordering::Relaxed);
                done += n;
            }
            end = piece.end();
        }
        self.film = Some((film.strip, end));
        let across = keys[film.keys.0 as usize..=film.keys.1 as usize].iter().filter(|k| k.right > k.left)
            .fold([1.0f32, 0.0f32], |s, k| [s[0].min(k.left - 1e-3), s[1].max(k.right + 1e-3)]);
        self.painted = end > film.row && across[0] < across[1];
        let info = GridInfo { origin, first: (film.row % ring) as u32, painted: end.saturating_sub(film.row).min(ring) as u32, ring: ring as u32,
            scale: film.scale, lead: film.lead as f32, lit_row: (film.row - film.lit_base()) as f32, span: [across[0].max(0.0), across[1].min(1.0)], _pad2: [0.0; 2] };
        to.write(&self.info, &mut self.info_held, bytemuck::bytes_of(&info));
    }

    /// Textures for `rows` rows along time and `cols` pixels along the keys, and the column texture for
    /// these key positions. False if a column is under two naturals or two sharps.
    #[allow(clippy::too_many_arguments)]
    fn fit(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, rows: u32, cols: u32, height: u32, keys: &[KeyPosition; 256],
        key_buffer: &wgpu::Buffer, globals_buffer: &wgpu::Buffer) -> bool
    {
        let bits: Vec<u32> = keys[..crate::KEYS].iter().flat_map(|k| [k.left.to_bits(), k.right.to_bits()]).collect();
        if self.textures.as_ref().is_none_or(|t| t.0 != rows || t.1 != cols || t.2.height() != height) {
            let texture = |label, width, height| device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label), size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2, format: wgpu::TextureFormat::Rgba8Uint,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST, view_formats: &[],
            });
            let (grid, column) = (texture("grid.cells", rows, height), texture("grid.columns", cols, 1));
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("grid.bind_group"), layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: key_buffer.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: globals_buffer.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: self.info.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&grid.create_view(&Default::default())) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&column.create_view(&Default::default())) },
                ],
            });
            self.textures = Some((rows, cols, grid, column, bind_group));
            (self.columns_of, self.painted_from, self.film) = (None, None, None); // the new textures are empty
        }
        if self.columns_of.as_ref().is_none_or(|(c, b)| *c != cols || *b != bits) {
            self.columns_of = None;
            if !grid_columns(keys, cols as usize, &mut self.columns) { return false; }
            write_texels(queue, &self.textures.as_ref().unwrap().3, 0, &self.columns, 0, cols, cols, 1);
            self.columns_of = Some((cols, bits));
        }
        true
    }

    fn draw(&self, render_pass: &mut wgpu::RenderPass<'static>) {
        let Some((.., bind_group)) = &self.textures else { return };
        if !self.painted { return; }
        render_pass.set_pipeline(&self.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        render_pass.draw(0..6, 0..1);
    }
}

/// Writes `width` x `height` texels at column `x`, from `texels` in rows of `stride`, `from` into each.
#[allow(clippy::too_many_arguments)]
fn write_texels(queue: &wgpu::Queue, texture: &wgpu::Texture, x: u32, texels: &[[u8; 4]], from: usize, stride: u32, width: u32, height: u32) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d { x, y: 0, z: 0 }, aspect: wgpu::TextureAspect::All },
        bytemuck::cast_slice(texels),
        wgpu::TexelCopyBufferLayout { offset: from as u64 * 4, bytes_per_row: Some(stride * 4), rows_per_image: None },
        wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
    );
}

/// For each pixel column across the keys, the natural (r) and sharp (g) covering its centre, 255 for
/// none. In the piano layout every sharp is drawn in front of every natural, so the sharp's note shows
/// where it has one; the even layout never overlaps. False: some column is under two of one kind.
fn grid_columns(keys: &[KeyPosition; 256], cols: usize, out: &mut Vec<[u8; 4]>) -> bool {
    out.clear();
    out.resize(cols, [255, 255, 0, 0]);
    let n = cols as f32;
    for (key, k) in keys[..crate::KEYS].iter().enumerate() {
        let (lo, hi) = (pixel_span(k.left * n, cols), pixel_span(k.right * n, cols));
        // 255 means none in `out`, so key 255 can't be drawn from the grid.
        if key == 255 && hi > lo { return false; }
        let kind = crate::is_black_key(key as u8) as usize;
        for c in &mut out[lo..hi.max(lo)] {
            if c[kind] != 255 { return false; }
            c[kind] = key as u8;
        }
    }
    true
}

/// The first pixel whose centre is at or past `edge` (clamped to 0..=n).
#[inline(always)]
fn pixel_span(edge: f32, n: usize) -> usize { ((edge - 0.5).ceil().clamp(0.0, n as f32) as i32) as usize }

/// Whole rows in `d` (>= 0), up to 3: as `d.floor().min(3.0)`, without the library call.
fn rows_up_to_3(d: f32) -> u8 { (d >= 1.0) as u8 + (d >= 2.0) as u8 + (d >= 3.0) as u8 }

/// One key's notes this frame (front to back) and its rows painted so far, kept between frames.
#[derive(Default)]
struct KeyCells { notes: Vec<NoteInstance>, done: Vec<u64> }

/// Fills `texels` (`KEYS` keys x `rows`) with the frontmost of `ring`'s notes at each row, its ends
/// computed as the note shader computes them: RGB colour; alpha bits 0-1 whole rows from its start
/// border to the row's centre (up to 3; 3 without a border), bits 2-3 the same to its end border, bit
/// 4 thin, bit 5 a note. False if no note shows. Keys are painted in parallel, each from its own
/// notes, so a key's work stays in a few kilobytes.
fn paint_grid(ring: &InstanceRing, g: &GlobalsUniform, rows: usize, texels: &mut Vec<[u8; 4]>, keys: &mut Vec<KeyCells>) -> bool {
    use rayon::prelude::*;
    keys.resize_with(crate::KEYS, Default::default);
    for key in keys.iter_mut() { key.notes.clear(); }
    for note in ring.iter() { keys[note.key()].notes.push(*note); }
    texels.clear();
    texels.resize(rows * crate::KEYS, [0; 4]);
    texels.par_chunks_mut(rows).zip(keys.par_iter_mut())
        .map(|(cells, key)| !key.notes.is_empty() && paint_key(&key.notes, &mut key.done, g, cells))
        .reduce(|| false, |a, b| a || b)
}

/// `paint_grid` for one key: `cells` is its row of texels. With SSE4.1 where the CPU has it (any
/// x86-64 since 2008): the default target rounds floats with library calls, several times slower.
fn paint_key(notes: &[NoteInstance], done: &mut Vec<u64>, g: &GlobalsUniform, cells: &mut [[u8; 4]]) -> bool {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.1") {
        #[target_feature(enable = "sse4.1")]
        unsafe fn sse41(notes: &[NoteInstance], done: &mut Vec<u64>, g: &GlobalsUniform, cells: &mut [[u8; 4]]) -> bool {
            paint_key_with(notes, done, g, cells)
        }
        // SAFETY: the CPU has SSE4.1 (checked above).
        return unsafe { sse41(notes, done, g, cells) };
    }
    paint_key_with(notes, done, g, cells)
}

#[inline(always)]
fn paint_key_with(notes: &[NoteInstance], done: &mut Vec<u64>, g: &GlobalsUniform, cells: &mut [[u8; 4]]) -> bool {
    let rows = cells.len();
    // A bit per row once painted.
    done.clear();
    done.resize(rows.div_ceil(64), 0);
    // The first row at or after `r` not yet painted (`hi` or more if none before it).
    #[inline(always)]
    fn free(done: &[u64], mut r: usize, hi: usize) -> usize {
        while r < hi {
            let open = !done[r / 64] >> (r % 64);
            if open != 0 { return r + open.trailing_zeros() as usize; }
            r = (r / 64 + 1) * 64;
        }
        hi
    }
    let now = g.now_us[0] as u64 | (g.now_us[1] as u64) << 32;
    let time_px = if g.horizontal != 0 { g.win_width } else { g.win_height };
    let height = g.height_time.max(1e-6);
    let mut any = false;
    // Instances come front to back: the first to reach a row keeps it, as the depth test does.
    for note in notes {
        let start = note.start_us[0] as u64 | ((note.start_us[1] & 0xFFFF) as u64) << 32;
        let whole = f32::from_bits(note.start_us[1] & 0x7FFF_0000);
        let edges = (note.key_color & 0x80 == 0) as u32 | ((note.len >= 0.0) as u32) << 1;
        let length = note.len.abs();
        let delta = start.abs_diff(now) as f32;
        let sign = if start < now { -1.0 } else { 1.0 };
        let (first, last) = if g.row_mode != 0 {
            let start_us = sign * delta + g.time_shift * 1e6;
            let s = (start_us - if edges & 1 == 0 { 2.0 } else { 0.0 }) / g.row_us;
            let e = (start_us + length * 1e6) / g.row_us;
            let p = g.row_phase;
            let first = (s + p - 0.5).ceil() - p;
            let mut last = ((e + p - 0.5).ceil() - p).max(first);
            if edges == 3 {
                last = last.max(first + 1.0);
                if g.row_mode == 2 && e - s < 0.5 { last = first; }
            }
            (first.clamp(0.0, time_px), last.clamp(0.0, time_px))
        } else {
            let start = sign * delta.mul_add(1e-6, delta * 2.524_757_3e-15) + g.time_shift;
            ((start / height).clamp(0.0, 1.0) * time_px, ((start + length) / height).clamp(0.0, 1.0) * time_px)
        };
        let (lo, hi) = (pixel_span(first, rows), pixel_span(last, rows));
        let mut row = free(done, lo, hi);
        if row >= hi { continue; }
        let measured = if whole > 0.0 { whole / height * 2.0 * time_px } else { (last - first) * 2.0 };
        let flags = ((measured < 7.0) as u8) << 4 | 32;
        let color = note.key_color.to_be_bytes();
        while row < hi {
            let centre = row as f32 + 0.5;
            let from_start = if edges & 1 != 0 { rows_up_to_3(centre - first) } else { 3 };
            let to_end = if edges & 2 != 0 { rows_up_to_3(last - centre) } else { 3 };
            cells[row] = [color[0], color[1], color[2], from_start | to_end << 2 | flags];
            any = true;
            done[row / 64] |= 1 << (row % 64);
            row = free(done, row + 1, hi);
        }
    }
    any
}

/// Offscreen use of the real pipeline for `--benchmark-render`.
pub struct RenderBenchmark {
    /// The note shader's `row_mode` (see `NoteView`).
    pub row_mode: u32,
    device: wgpu::Device,
    queue: wgpu::Queue,
    belt: wgpu::util::StagingBelt,
    pipeline: NotePipeline,
    reference: NotePipeline,
    color_texture: wgpu::Texture,
    color: wgpu::TextureView,
    depth: wgpu::TextureView,
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    readback: wgpu::Buffer,
    width: u32,
    height: u32,
}

impl RenderBenchmark {
    pub fn new(device: wgpu::Device, queue: wgpu::Queue, width: u32, height: u32) -> Self {
        let texture = |format, label, usage| device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
        });
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let color_texture = texture(format, "bench.color", wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC);
        let color = color_texture.create_view(&Default::default());
        let depth = texture(DEPTH_FORMAT, "bench.depth", wgpu::TextureUsages::RENDER_ATTACHMENT).create_view(&Default::default());
        let pipeline = NotePipeline::new(&device, format);
        // The previous shader/vertex layout, for an actual GPU pixel comparison.
        let mut source = include_str!("../shaders/notes-reference.wgsl").replace("\r\n", "\n").replace(
            "@location(0) start_us: vec2<u32>,\n    @location(1) length: f32,\n    @location(2) key_color: u32,",
            "@location(0) start_length: vec2<f32>,\n    @location(1) key_color: u32,\n    @location(2) border_width: u32,",
        );
        let first = source.find("    // Subtract integer microseconds before").unwrap();
        let end = source.find("    var start_clip").unwrap();
        source.replace_range(first..end,
            // With the note shader's whole pixel rows (vertical, flat: all the benchmark draws).
            "    let real_length = input.start_length.y;\n    let start = input.start_length.x;\n    var start_norm = clamp(start / safe_height, 0.0, 2.0);\n    var end_norm = clamp((start + real_length) / safe_height, 0.0, 2.0);\n    if (globals.row_mode != 0u) {\n        let s = start * 1e6 / globals.row_us;\n        let e = (start + real_length) * 1e6 / globals.row_us;\n        let first = ceil(s + globals.row_phase - 0.5) - globals.row_phase;\n        var last = max(ceil(e + globals.row_phase - 0.5) - globals.row_phase, first + 1.0);\n        if (globals.row_mode == 2u && e - s < 0.5) { last = first; }\n        start_norm = clamp(first / globals.win_height, 0.0, 2.0);\n        end_norm = clamp(last / globals.win_height, 0.0, 2.0);\n    }\n\n");
        let fields = "    now_hi: u32,\n};";
        assert!(source.contains(fields), "notes-reference.wgsl changed");
        source = source.replace(fields, "    now_hi: u32,\n    time_shift: f32,\n    horizontal: u32,\n    playhead: f32,\n    brightness: f32,\n    depth_base: f32,\n    depth_scale: f32,\n    perspective_far: f32,\n    perspective_near: f32,\n    block_height: f32,\n    row_mode: u32,\n    row_phase: f32,\n    row_us: f32,\n};");
        source = source.replace("out.border_width = 1.0;", "out.border_width = f32(input.border_width);");
        let reference = NotePipeline::with_shader(&device, format, &source, NoteInput::Reference);
        let queries = device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("bench.timestamps"), ty: wgpu::QueryType::Timestamp, count: 2,
        });
        let buffer = |usage, label| device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label), size: 16, usage, mapped_at_creation: false,
        });
        let resolved = buffer(wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC, "bench.resolved");
        let readback = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST, "bench.readback");
        Self { row_mode: 1, belt: belt(), device, queue, pipeline, reference, color_texture, color, depth, queries, resolved, readback, width, height }
    }

    /// CPU upload time and GPU vertex/fragment time (timestamp queries, excluding readback).
    pub fn frame(&mut self, instances: &Arc<InstanceRing>, keys: &[KeyPosition; 256], height_time: f32, now_us: u64) -> (Duration, Duration) {
        let t0 = Instant::now();
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.pipeline.upload(&self.device, &self.queue, &mut Writer { belt: &mut self.belt, encoder: &mut encoder, device: &self.device }, instances, keys,
            NoteView { row_mode: self.row_mode, ..NoteView::vertical(height_time, now_us, 1.0, 0) }.globals(self.width as f32, self.height as f32), [0.0; 2]);
        let upload = t0.elapsed();
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("bench.notes"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.color, resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: Some(wgpu::RenderPassTimestampWrites {
                    query_set: &self.queries, beginning_of_pass_write_index: Some(0), end_of_pass_write_index: Some(1),
                }),
                occlusion_query_set: None,
            }).forget_lifetime();
            self.pipeline.draw(&mut pass);
        }
        encoder.resolve_query_set(&self.queries, 0..2, &self.resolved, 0);
        encoder.copy_buffer_to_buffer(&self.resolved, 0, &self.readback, 0, 16);
        self.belt.finish();
        self.queue.submit([encoder.finish()]);
        self.belt.recall();
        let (tx, rx) = std::sync::mpsc::channel();
        self.readback.slice(..).map_async(wgpu::MapMode::Read, move |r| { let _ = tx.send(r); });
        self.device.poll(wgpu::PollType::Wait).unwrap();
        rx.recv().unwrap().unwrap();
        let data = self.readback.slice(..).get_mapped_range();
        let times: &[u64] = bytemuck::cast_slice(&data);
        let ns = (times[1] - times[0]) as f64 * self.queue.get_timestamp_period() as f64;
        drop(data);
        self.readback.unmap();
        (upload, Duration::from_secs_f64(ns * 1e-9))
    }

    pub fn reference_frame(&mut self, instances: &Arc<InstanceRing>, keys: &[KeyPosition; 256], height_time: f32, now_us: u64) {
        mem::swap(&mut self.pipeline, &mut self.reference);
        self.frame(instances, keys, height_time, now_us);
        mem::swap(&mut self.pipeline, &mut self.reference);
    }

    pub fn pixels(&self) -> Vec<u8> {
        let stride = (self.width * 4).div_ceil(256) * 256;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bench.pixels"), size: stride as u64 * self.height as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &self.color_texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &buffer, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: None } },
            wgpu::Extent3d { width: self.width, height: self.height, depth_or_array_layers: 1 },
        );
        self.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| { let _ = tx.send(r); });
        self.device.poll(wgpu::PollType::Wait).unwrap();
        rx.recv().unwrap().unwrap();
        let data = buffer.slice(..).get_mapped_range();
        data.chunks(stride as usize).flat_map(|row| row[..self.width as usize * 4].iter().copied()).collect()
    }
}

/// Offscreen notes for video export: the notes pipeline in the top `note_height` rows,
/// the rest left to the caller (keyboard), read back as RGBA.
pub struct Offscreen {
    device: wgpu::Device,
    queue: wgpu::Queue,
    belt: wgpu::util::StagingBelt,
    /// One buffer set per layer, sharing the first's compiled pipeline.
    layers: Vec<NotePipeline>,
    color_texture: wgpu::Texture,
    color: wgpu::TextureView,
    depth: wgpu::TextureView,
    readback: wgpu::Buffer,
    stride: u32,
    width: u32,
    height: u32,
    /// Tests: one GPU user at a time (parallel devices sometimes hung the whole test run).
    /// Last, so it is released after the device.
    #[cfg(test)]
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// The grid's cells as painted from instances, for the strip's tests.
#[cfg(test)]
pub fn grid_cells(ring: &InstanceRing, view: NoteView, width: usize, rows: usize) -> Vec<[u8; 4]> {
    let mut texels = Vec::new();
    paint_grid(ring, &view.globals(width as f32, rows as f32), rows, &mut texels, &mut Vec::new());
    texels
}

#[cfg(test)]
pub(crate) static GPU_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Offscreen {
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        #[cfg(test)]
        let serial = GPU_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends: backends(Default::default()), ..wgpu::InstanceDescriptor::from_env_or_default() });
        let adapter = pollster_block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .map_err(|e| format!("no GPU adapter: {e}"))?;
        let (device, queue) = pollster_block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_limits: adapter.limits(), memory_hints: MEMORY, ..Default::default()
        })).map_err(|e| format!("GPU device: {e}"))?;
        let texture = |format, label, usage| device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label), size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2, format, usage, view_formats: &[],
        });
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let color_texture = texture(format, "export.color", wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC);
        let color = color_texture.create_view(&Default::default());
        let depth = texture(DEPTH_FORMAT, "export.depth", wgpu::TextureUsages::RENDER_ATTACHMENT).create_view(&Default::default());
        let pipeline = NotePipeline::new(&device, format);
        let stride = (width * 4).div_ceil(256) * 256;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("export.readback"), size: stride as u64 * height as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false,
        });
        Ok(Self { belt: belt(), device, queue, layers: vec![pipeline], color_texture, color, depth, readback, stride, width, height,
            #[cfg(test)] _serial: serial })
    }

    /// Draws `layers` in order into `viewport` (x, y, width, height in pixels) and copies the
    /// whole target into `out` (width * height * 4 bytes).
    pub fn render(&mut self, layers: &[LayerDraw], keys: &[KeyPosition; 256], viewport: [u32; 4],
        background: [u8; 3], out: &mut Vec<u8>)
    {
        while self.layers.len() < layers.len() { let next = self.layers[0].sibling(&self.device); self.layers.push(next); }
        let [vx, vy, vw, vh] = viewport.map(|v| v as f32);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        for (pipeline, layer) in self.layers.iter_mut().zip(layers) {
            pipeline.upload(&self.device, &self.queue, &mut Writer { belt: &mut self.belt, encoder: &mut encoder, device: &self.device }, &layer.instances, keys, layer.view.globals(vw, vh), [vx, vy]);
        }
        self.belt.finish();
        self.queue.submit([encoder.finish()]);
        self.belt.recall();
        self.finish(layers.len(), viewport, background, out);
    }

    /// `render` for a strip (see `Film`).
    #[cfg(test)]
    pub fn render_film(&mut self, film: &Film, view: NoteView, keys: &[KeyPosition; 256], viewport: [u32; 4], out: &mut Vec<u8>) {
        self.render_films(&[(film.clone(), view)], keys, viewport, out);
    }

    #[cfg(test)]
    pub fn render_films(&mut self, films: &[(Film, NoteView)], keys: &[KeyPosition; 256], viewport: [u32; 4], out: &mut Vec<u8>) {
        while self.layers.len() < films.len() { let next = self.layers[0].sibling(&self.device); self.layers.push(next); }
        let [vx, vy, vw, vh] = viewport.map(|v| v as f32);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        for (pipeline, (film, view)) in self.layers.iter_mut().zip(films) {
            pipeline.upload_film(&self.device, &self.queue, &mut Writer { belt: &mut self.belt, encoder: &mut encoder, device: &self.device }, film, keys, &view.globals(vw, vh), [vx, vy]);
        }
        self.belt.finish();
        self.queue.submit([encoder.finish()]);
        self.belt.recall();
        self.finish(films.len(), viewport, [0, 0, 0], out);
    }

    /// Draws the first `layers` buffer sets as uploaded.
    fn finish(&mut self, layers: usize, viewport: [u32; 4], background: [u8; 3], out: &mut Vec<u8>) {
        let [vx, vy, vw, vh] = viewport.map(|v| v as f32);
        let bg = background.map(|c| c as f64 / 255.0);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("export.notes"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.color, resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color { r: bg[0], g: bg[1], b: bg[2], a: 1.0 }), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth,
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: None, occlusion_query_set: None,
            }).forget_lifetime();
            pass.set_viewport(vx, vy, vw, vh, 0.0, 1.0);
            for pipeline in &self.layers[..layers] { pipeline.draw(&mut pass); }
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &self.color_texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &self.readback, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(self.stride), rows_per_image: None } },
            wgpu::Extent3d { width: self.width, height: self.height, depth_or_array_layers: 1 },
        );
        self.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        self.readback.slice(..).map_async(wgpu::MapMode::Read, move |r| { let _ = tx.send(r); });
        self.device.poll(wgpu::PollType::Wait).unwrap();
        rx.recv().unwrap().unwrap();
        let row = self.width as usize * 4;
        out.clear();
        {
            let data = self.readback.slice(..).get_mapped_range();
            for rows in data.chunks(self.stride as usize).take(self.height as usize) { out.extend_from_slice(&rows[..row]); }
        }
        self.readback.unmap();
    }
}

pub(crate) fn pollster_block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    use std::{sync::Arc, task::{Context, Poll, Wake, Waker}};
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark { fn wake(self: Arc<Self>) { self.0.unpark(); } }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn colour_grid_keeps_the_front_note_and_its_border_rows() {
        // 900 rows of 1 ms each, the row grid aligned with now.
        const NOW: u64 = 10_000_000;
        let g = NoteView::vertical(0.9, NOW, 1.0, 0).globals(1920.0, 900.0);
        let note = |key: u32, start_ms: u64, len: f32, color: u32| NoteInstance {
            start_us: [(NOW + start_ms * 1000) as u32, 0], len, key_color: key | color << 8 };
        let ring = InstanceRing::from_ordered([
            note(60, 10, 0.005, 0xAA0000),        // rows 10..15, in front
            note(60, 12, 0.010, 0x00BB00),        // rows 12..22, behind it
            note(61 | 0x80, 0, 0.002, 0x0000CC),  // rows 0..2, a piece without a start border
        ]);
        let (mut texels, mut keys) = (Vec::new(), Vec::new());
        assert!(paint_grid(&ring, &g, 900, &mut texels, &mut keys));
        let cell = |key: usize, row: usize| texels[key * 900 + row];
        // Alpha: from start (bits 0-1), to end (2-3), thin (4), a note (5).
        assert_eq!(cell(60, 9), [0; 4]);
        assert_eq!(cell(60, 10), [0xAA, 0, 0, 32 | 3 << 2]);
        assert_eq!(cell(60, 12), [0xAA, 0, 0, 32 | 2 | 2 << 2]);
        assert_eq!(cell(60, 14), [0xAA, 0, 0, 32 | 3]);
        assert_eq!(cell(60, 15), [0, 0xBB, 0, 32 | 3 | 3 << 2]);
        assert_eq!(cell(60, 20), [0, 0xBB, 0, 32 | 3 | 1 << 2]);
        assert_eq!(cell(60, 21), [0, 0xBB, 0, 32 | 3]);
        assert_eq!(cell(60, 22), [0; 4]);
        assert_eq!(cell(61, 0), [0, 0, 0xCC, 32 | 16 | 3 | 1 << 2]);
        assert_eq!(cell(61, 1), [0, 0, 0xCC, 32 | 16 | 3]);
        assert_eq!(cell(61, 2), [0; 4]);
        assert!(!paint_grid(&InstanceRing::default(), &g, 900, &mut texels, &mut keys));
        // The piano layout's sharps overlap naturals; the grid gives each column one of each.
        let mut positions = [KeyPosition::zeroed(); 256];
        for (p, (l, r)) in crate::key_columns(true, 21, 108).into_iter().enumerate() { (positions[p].left, positions[p].right) = (l, r); }
        let mut columns = Vec::new();
        assert!(grid_columns(&positions, 1920, &mut columns));
        assert!(columns.iter().any(|c| c[0] != 255 && c[1] != 255));
    }

    /// Key bit 7 rides in the start's sign bit and does not disturb the rest of the instance.
    #[test]
    fn instance_keeps_all_eight_key_bits() {
        for pitch in [0u8, 60, 127, 128, 155, 200, 255] {
            for (start, whole) in [(0u64, 0u64), (123_456_789_012, 7_000_000)] {
                let note = crate::NoteSegment { source: 0, start_us: start, end_us: start + 2_000_000, track: 0, channel: 0, pitch };
                let n = NoteInstance::new(&note, egui::Color32::from_rgb(10, 20, 30), whole);
                assert_eq!(n.key(), pitch as usize);
                assert_eq!(n.key_color & 0x80, 0, "no start border bit");
                assert_eq!(n.start_us[0] as u64 | ((n.start_us[1] & 0xFFFF) as u64) << 32, start);
                let w = f32::from_bits(n.start_us[1] & 0x7FFF_0000);
                assert!(w >= 0.0 && (whole == 0) == (w == 0.0));
            }
        }
    }

    #[test]
    fn instance_slots_survive_selection_changes_and_reuse_expired_space() {
        const B: u64 = 1 << EXPIRY_SHIFT; // expiry is reclaimed per bucket
        let a = NoteInstance { start_us: [10, 0], len: 1.0, key_color: 60 };
        let b = NoteInstance { start_us: [20, 0], len: 2.0, key_color: 61 };
        let mut ring = InstanceRing::default();
        ring.begin(0);
        let slot_a = ring.push(a, 100 * B);
        let slot_b = ring.push(b, 200 * B);
        let version = ring.meta[slot_b as usize].version;
        ring.begin(50 * B);
        ring.push_slot(slot_b);
        ring.push_slot(slot_a);
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.meta[slot_b as usize].version, version);
        ring.begin(101 * B);
        let c = NoteInstance { start_us: [30, 0], ..a };
        assert_eq!(ring.push(c, 300 * B), slot_a);
        assert_eq!(ring.slots.len(), 2);
        assert_ne!(ring.meta[slot_a as usize].version, version);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![c]);
    }

    #[test]
    fn cap_sheds_sharps_then_naturals_newest_first_and_is_not_sticky() {
        let n = |start: u32, pitch| NoteInstance { start_us: [start, 0], len: 1.0, key_color: pitch };
        // Newest-first draw list: sharps pass, then naturals pass.
        let notes = [n(30, 61), n(10, 61), n(40, 60), n(20, 60), n(0, 62)];
        let mut ring = InstanceRing::from_ordered(notes);
        ring.cap(4, 100, true);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![n(10, 61), n(40, 60), n(20, 60), n(0, 62)]);
        let mut ring = InstanceRing::from_ordered(notes);
        ring.cap(2, 100, true);
        assert_eq!(ring.iter().copied().collect::<Vec<_>>(), vec![n(20, 60), n(0, 62)]);
        let original = ring.clone();
        ring.cap(0, 100, true);
        assert_eq!(ring, original);
        // A fresh frame with the same notes shows them all again.
        ring.begin(100);
        for slot in 0..5 { ring.push_slot(slot); }
        assert_eq!(ring.len(), 5);
    }

    #[test]
    fn pushed_since_lists_only_newer_slots_and_none_once_trimmed() {
        let n = NoteInstance { start_us: [0, 0], len: 1.0, key_color: 60 };
        let (mut ring, end) = (InstanceRing::default(), 1u64 << 40);
        ring.begin(0);
        let a = ring.push(n, end);
        let cursor = ring.pushes();
        let (b, c) = (ring.push(n, end), ring.push(n, end));
        assert_eq!(ring.pushed_since(cursor), Some(&[b, c][..]));
        assert_eq!(ring.pushed_since(0), Some(&[a, b, c][..]));
        assert_eq!(ring.pushed_since(ring.pushes()), Some(&[][..]));
        // Reusing three slots over and over keeps the table small but the history long: trimmed.
        for _ in 0..3 * PUSH_HISTORY { let s = ring.push(n, end); ring.retire(s); }
        let total = ring.pushes();
        ring.begin(1);
        assert_eq!(ring.pushes(), total, "trimming drops old pushes, it does not forget how many there were");
        assert_eq!(ring.pushed_since(0), None);
        assert_eq!(ring.pushed_since(total), Some(&[][..]));
    }

    const NOW: u64 = 1_000_000;

    /// One pitch-60 note, `offset` seconds after `NOW`, `len` seconds long, flat colour.
    fn one_note(offset: f32, len: f32, [r, g, b]: [u8; 3]) -> Arc<InstanceRing> {
        let start = NOW + (offset * 1e6) as u64;
        Arc::new(InstanceRing::from_ordered([NoteInstance { start_us: [start as u32, 0], len,
            key_color: 60 | (r as u32) << 24 | (g as u32) << 16 | (b as u32) << 8 }]))
    }

    fn keys() -> [KeyPosition; 256] {
        let mut keys = [KeyPosition { left: 0.0, right: 0.0, lit_from: 0.0, lit_to: 0.0 }; 256];
        (keys[60].left, keys[60].right) = (0.25, 0.5);
        keys
    }

    fn draw(gpu: &mut Offscreen, layers: &[LayerDraw]) -> impl Fn(u32, u32) -> [u8; 3] {
        let mut out = Vec::new();
        gpu.render(layers, &keys(), [0, 0, 64, 64], [0, 0, 0], &mut out);
        move |x, y| { let i = (y as usize * 64 + x as usize) * 4; [out[i], out[i + 1], out[i + 2]] }
    }

    #[test]
    fn horizontal_mode_turns_the_vertical_picture_sideways() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        let instances = one_note(0.0, 0.5, [255, 0, 0]);
        let view = NoteView::vertical(1.0, NOW, -1.0, 1);
        let px = draw(&mut gpu, &[LayerDraw { instances: instances.clone(), view }]);
        assert_eq!((px(24, 48), px(24, 8)), ([255, 0, 0], [0, 0, 0]));
        let px = draw(&mut gpu, &[LayerDraw { instances, view: NoteView { horizontal: true, ..view } }]);
        assert_eq!((px(8, 40), px(56, 40), px(24, 48)), ([255, 0, 0], [0, 0, 0], [0, 0, 0]));
    }

    #[test]
    fn playhead_lights_crossing_notes_and_fades_the_past() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        let view = NoteView { horizontal: true, playhead: 0.5, ..NoteView::vertical(1.0, NOW, -1.0, 1) };
        // Time norm n is at x = 64 n (origin on the left); the key spans y 32..48.
        let crossing = draw(&mut gpu, &[LayerDraw { instances: one_note(0.25, 0.5, [255, 0, 0]), view }]);
        let future = draw(&mut gpu, &[LayerDraw { instances: one_note(0.6, 0.3, [255, 0, 0]), view }]);
        assert!(crossing(36, 40)[1] > 60, "a note on the playhead is lit: {:?}", crossing(36, 40));
        assert_eq!(future(50, 40), [255, 0, 0]);
        let past = draw(&mut gpu, &[LayerDraw { instances: one_note(0.1, 0.3, [255, 0, 0]), view }]);
        assert!(past(9, 40)[0] + 40 < past(22, 40)[0], "older is darker: {:?} {:?}", past(9, 40), past(22, 40));
    }

    #[test]
    fn brightness_and_depth_ranges_order_layers() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        let view = NoteView::vertical(1.0, NOW, -1.0, 1);
        let red = LayerDraw { instances: one_note(0.0, 0.5, [255, 0, 0]), view: NoteView { depth: [0.0, 0.5], ..view } };
        let green = LayerDraw { instances: one_note(0.0, 0.5, [0, 255, 0]), view: NoteView { depth: [0.5, 0.5], brightness: 0.5, ..view } };
        let px = draw(&mut gpu, &[red.clone(), green.clone()]);
        assert_eq!(px(24, 48), [255, 0, 0]);
        let red = LayerDraw { view: NoteView { depth: [0.5, 0.5], ..red.view }, ..red };
        let green = LayerDraw { view: NoteView { depth: [0.0, 0.5], ..green.view }, ..green };
        let [r, g, b] = draw(&mut gpu, &[red, green])(24, 48);
        assert!(r == 0 && b == 0 && (100..=140).contains(&g), "dim green wins: {r} {g} {b}");
    }

    fn persp() -> NoteView { NoteView { perspective_far: 0.3, ..NoteView::vertical(1.0, NOW, -1.0, 1) } }

    #[test]
    fn perspective_keeps_near_notes_and_squeezes_far_ones() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        let near = draw(&mut gpu, &[LayerDraw { instances: one_note(0.0, 0.05, [255, 0, 0]), view: persp() }]);
        assert_eq!(near(20, 62), [255, 0, 0]);
        let far = draw(&mut gpu, &[LayerDraw { instances: one_note(0.9, 0.1, [255, 0, 0]), view: persp() }]);
        assert_eq!((far(29, 1), far(18, 1)), ([255, 0, 0], [0, 0, 0]));
        assert!((0..4).all(|y| (0..26).all(|x| far(x, y) == [0, 0, 0])), "far columns converge on the centre");
    }

    #[test]
    fn perspective_clamps_sounding_notes_to_the_keyboard_line() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        let mut ring = InstanceRing::default();
        ring.begin(0);
        let start = NOW - 500_000;
        ring.push(NoteInstance { start_us: [start as u32, 0], len: 0.6, key_color: 60 | 255 << 24 }, u64::MAX);
        let px = draw(&mut gpu, &[LayerDraw { instances: Arc::new(ring), view: persp() }]);
        assert_eq!(px(20, 62), [255, 0, 0]);
        assert_eq!(px(20, 40), [0, 0, 0], "ends 0.1 s ahead, near the keyboard");
    }

    #[test]
    fn perspective_borders_are_even_on_both_sides() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // Shaded: the inside is the colour squared (255 stays 255), the border 40 % of it.
        let view = NoteView { flat_mode: 0, ..persp() };
        let px = draw(&mut gpu, &[LayerDraw { instances: one_note(0.0, 1.0, [255, 0, 0]), view }]);
        // Row 20: the note spans about x 23.6..32 there (8.4 px, wide enough not to fade).
        assert!(px(24, 20)[0] < 150 && px(31, 20)[0] < 150, "both sides bordered: {:?} {:?}", px(24, 20), px(31, 20));
        assert_eq!(px(28, 20)[0], 255);
    }

    #[test]
    fn perspective_measures_cut_pieces_by_their_whole_note() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // A 2 px piece of a half-second note: thin on screen, but not a thin note.
        let whole = (0.5f32.to_bits() >> 16) << 16;
        let start = NOW;
        // A cut piece: no start border (bit 7), no end border (negative length).
        let piece = NoteInstance { start_us: [start as u32, whole], len: -0.01, key_color: 60 | 0x80 | 255 << 24 };
        let view = NoteView { flat_mode: 0, ..persp() };
        let px = draw(&mut gpu, &[LayerDraw { instances: Arc::new(InstanceRing::from_ordered([piece])), view }]);
        assert_eq!(px(24, 63)[0], 255, "drawn in its colour, not darkened as thin");
    }

    #[test]
    fn perspective_near_narrows_the_keyboard_line() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // The keyboard line at depth 1.5: key 0.25..0.5 lands at about x 0.33..0.5 there.
        let view = NoteView { perspective_near: 1.5, ..persp() };
        let px = draw(&mut gpu, &[LayerDraw { instances: one_note(0.0, 0.05, [255, 0, 0]), view }]);
        assert_eq!((px(18, 62), px(26, 62)), ([0, 0, 0], [255, 0, 0]));
    }

    fn blocks() -> NoteView { NoteView { block_height: 0.15, ..persp() } }

    #[test]
    fn blocks_stand_up_from_the_plane() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // In flight 0.2..0.5 s ahead: flat it spans rows ~35..15, its top lifted to rows ~26..8.
        let flat = draw(&mut gpu, &[LayerDraw { instances: one_note(0.2, 0.3, [255, 0, 0]), view: persp() }]);
        let raised = draw(&mut gpu, &[LayerDraw { instances: one_note(0.2, 0.3, [255, 0, 0]), view: blocks() }]);
        assert_eq!((flat(28, 12), raised(28, 12)), ([0, 0, 0], [255, 0, 0]), "the top rises above the flat note");
        // Below the top's near edge is the near-end face, darker than the top.
        let [r, g, b] = raised(26, 30);
        assert!((170..=190).contains(&r) && g == 0 && b == 0, "near face {:?}", [r, g, b]);
    }

    #[test]
    fn cut_pieces_have_no_near_end() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // Bit 7: the piece continues an older part of its note, so it has no near end of its own.
        let start = NOW + 200_000;
        let piece = NoteInstance { start_us: [start as u32, 0], len: 0.3, key_color: 60 | 0x80 | 255 << 24 };
        let px = draw(&mut gpu, &[LayerDraw { instances: Arc::new(InstanceRing::from_ordered([piece])), view: blocks() }]);
        assert_eq!(px(26, 30), [0, 0, 0]);
    }

    #[test]
    fn sounding_blocks_sink_into_the_keyboard() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // At the keyboard line a sounding block is flat: its top, not a near-end wall.
        let px = draw(&mut gpu, &[LayerDraw { instances: one_note(-0.1, 0.4, [255, 0, 0]), view: blocks() }]);
        assert_eq!(px(20, 62), [255, 0, 0]);
    }

    #[test]
    fn nearer_blocks_hide_farther_ones() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // Green is newer (drawn on top by instance order) but starts where red ends, farther away:
        // red's raised top covers green's near face.
        let n = |offset: f32, c: u32| NoteInstance { start_us: [(NOW + (offset * 1e6) as u64) as u32, 0], len: 0.3, key_color: 60 | c << 8 };
        let ring = Arc::new(InstanceRing::from_ordered([n(0.3, 0x00FF00), n(0.0, 0xFF0000)]));
        let px = draw(&mut gpu, &[LayerDraw { instances: ring, view: blocks() }]);
        assert_eq!(px(27, 22), [255, 0, 0]);
    }

    #[test]
    fn perspective_keeps_narrow_far_notes_even_and_bright() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // Near the far edge (rows 1..3) this note is about 5 px wide: a 1 px PFA border leaves a 1..3 px inside that
        // comes and goes with pixel alignment (moire). It is one colour there, between the border's (20 %) and the inside's.
        let view = NoteView { flat_mode: 2, ..persp() };
        let px = draw(&mut gpu, &[LayerDraw { instances: one_note(0.8, 0.2, [255, 0, 0]), view }]);
        let lit: Vec<u8> = (1..4).flat_map(|y| (24..40).map(move |x| (x, y))).map(|(x, y)| px(x, y)[0]).filter(|&r| r > 0).collect();
        let (least, most) = (*lit.iter().min().unwrap(), *lit.iter().max().unwrap());
        assert!(least >= 140 && most <= 165, "{least} to {most}");
    }

    /// The driver's threads can crash after a device is released (see `has_gpu`).
    #[cfg(windows)]
    #[test]
    fn the_directx_device_outlives_its_users() {
        use winapi::um::unknwnbase::IUnknown;
        // (keeps d3d12.dll loaded, not a device)
        let library = wgpu::Instance::new(&wgpu::InstanceDescriptor { backends: wgpu::Backends::DX12, ..Default::default() });
        let Ok(gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // SAFETY: `raw_device` is a COM pointer; `AddRef` keeps it valid until the `Release` below.
        let device = unsafe { gpu.device.as_hal::<wgpu::hal::api::Dx12, _, _>(|device| device.map(|device| {
            let device: *mut IUnknown = mem::transmute_copy(device.raw_device());
            (*device).AddRef();
            device
        })) };
        let Some(device) = device else { eprintln!("not DirectX, skipped"); return };
        let software = library.enumerate_adapters(wgpu::Backends::DX12).iter().all(|a| a.get_info().device_type == wgpu::DeviceType::Cpu);
        drop(gpu);
        let uses = unsafe { (*device).Release() };
        if software { eprintln!("no GPU, skipped"); return; } // (Windows' own renderer may be released)
        assert!(uses > 0, "this was the last use of the device");
    }

    #[test]
    fn a_computer_without_the_wanted_graphics_gets_any_other() {
        use wgpu::Backends as B;
        assert_eq!(pick(B::DX12, |b| b == B::DX12), B::DX12);
        let any = pick(B::DX12, |_| false);
        assert!(any.contains(B::VULKAN | B::GL | B::DX12), "{any:?}");
    }

    #[test]
    fn perspective_keeps_short_notes_bright() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        // About 2 px tall just above the keyboard: all border in flat views, as in Piano From Above.
        for flat_mode in [0, 2] {
            let px = draw(&mut gpu, &[LayerDraw { instances: one_note(0.0, 0.01, [255, 0, 0]), view: NoteView { flat_mode, ..persp() } }]);
            let most = (56..64).map(|y| px(24, y)[0]).max().unwrap();
            assert!((140..=200).contains(&most), "style {flat_mode}: {most}");
        }
    }

    #[test]
    fn vertex_input_fallback_draws_like_storage() {
        let Ok(mut gpu) = Offscreen::new(64, 64) else { eprintln!("no GPU, skipped"); return };
        let n = |offset: f32, len: f32, key: u32, c: u32| NoteInstance { start_us: [(NOW as i64 + (offset * 1e6) as i64) as u32, 0], len, key_color: key | c << 8 };
        let ring = Arc::new(InstanceRing::from_ordered([n(0.3, 0.3, 60, 0x00FF00), n(-0.1, 0.5, 60 | 0x80, 0xFF0000), n(0.1, 0.2, 60, 0x2040FF)]));
        let views = [NoteView::vertical(1.0, NOW, -1.0, 0), NoteView { flat_mode: 2, ..persp() }, blocks()];
        let storage: Vec<_> = views.iter().map(|&view| draw(&mut gpu, &[LayerDraw { instances: ring.clone(), view }])).collect();
        gpu.layers = vec![NotePipeline::with_input(&gpu.device, wgpu::TextureFormat::Rgba8Unorm, NoteInput::Vertex)];
        for (i, &view) in views.iter().enumerate() {
            let fallback = draw(&mut gpu, &[LayerDraw { instances: ring.clone(), view }]);
            assert!((0..64).all(|y| (0..64).all(|x| fallback(x, y) == storage[i](x, y))), "view {i} differs");
        }
    }

    #[test]
    fn note_shader_is_valid() {
        use egui_wgpu::wgpu::naga;
        let module = naga::front::wgsl::parse_str(include_str!("../shaders/notes.wgsl")).unwrap();
        naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::empty())
            .validate(&module)
            .unwrap();
    }
}

