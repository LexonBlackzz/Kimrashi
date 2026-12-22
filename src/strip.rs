//! The note strip: flat views as a film that scrolls.
//!
//! In flat views notes sit on pixel rows of a grid fixed in song time (see `RowGrid`), so what
//! a row shows depends on the song and never on the moment it is drawn. A painter thread works
//! out each row once, ahead of the playhead, and a frame only uploads the rows that are new and
//! scrolls (see `gpu::Film`). The frame never waits for another thread: a synth that takes
//! every core stalls the painter, which has rows in hand, and not the picture. While a new strip
//! is painted (a seek, another note speed, other colours) the old one stays up.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use eframe::egui::Color32;
use rayon::prelude::*;

use crate::{gpu, parser::TrackReader, NoteSegment, RowGrid, VisualSong, KEYS};

/// How far ahead rows are painted, if the ring has room (song µs).
const AHEAD_US: f64 = 10e6;
/// Painted rows kept behind the playhead: pausing can step the clock back a little.
const BEHIND_US: f64 = 250e3;
/// The painter's step: small, so that rows keep coming while it gets little CPU.
const STEP_US: f64 = 50e3;
const MAX_STEP_ROWS: f64 = 512.0;
/// The clock moving this far between two frames is a seek (song µs).
const JUMP_US: u64 = 250_000;
/// A border is at most this many rows deep: how near its end a row must be to show it.
const BORDER_ROWS: u64 = 3;

/// Cell flags (alpha), as `gpu::paint_grid` writes them, and one for the keyboard line: the piece
/// begins where its note does, so the note keeps its border there while it sounds. (Nothing marks
/// the far edge: a note that comes in over it has not ended there.)
const FAR: u8 = 3;
const THIN: u8 = 16;
const NOTE: u8 = 32;
const OWN_START: u8 = 64;

/// A run of finished rows, for every key: row `first + r` of `key` is at `key * count + r`.
pub struct Rows {
    pub first: u64,
    pub count: usize,
    pub texels: Vec<[u8; 4]>,
}

impl Rows {
    pub fn end(&self) -> u64 { self.first + self.count as u64 }
}

/// A note in whole rows: `first..last`.
#[derive(Clone, Copy)]
struct Span {
    first: u64,
    last: u64,
    color: Color32,
}

/// The rows a note is in front for, once they are known.
struct Piece {
    span: Span,
    from: u64,
    to: u64,
}

/// One key: which note is in front at each row.
#[derive(Default)]
struct KeyPainter {
    /// Sounding notes, the front one last. Later notes are in front, so one that ends no later than
    /// a note after it never shows again and leaves: ends only fall from the bottom to the top.
    sounding: Vec<Span>,
    /// The front note shows from here.
    from: u64,
    pieces: Vec<Piece>,
}

impl KeyPainter {
    /// Ends the notes that end by `row`.
    fn run_to(&mut self, row: u64) {
        while let Some(&span) = self.sounding.last().filter(|s| s.last <= row) {
            self.pieces.push(Piece { span, from: self.from, to: span.last });
            self.from = span.last;
            self.sounding.pop();
        }
    }

    /// The next note, in drawing order (they begin at the same row as the last one or later).
    fn add(&mut self, note: Span) {
        self.run_to(note.first);
        if let Some(&span) = self.sounding.last() {
            if self.from < note.first { self.pieces.push(Piece { span, from: self.from, to: note.first }); }
        }
        while self.sounding.last().is_some_and(|s| s.last <= note.last) { self.sounding.pop(); }
        self.sounding.push(note);
        self.from = self.from.max(note.first);
    }

    /// Fills `cells`, the rows from `first` on. Every event up to `BORDER_ROWS` past them has been seen.
    fn paint(&mut self, first: u64, cells: &mut [[u8; 4]]) {
        let end = first + cells.len() as u64;
        let mut fill = |span: Span, from: u64, to: u64| {
            let [r, g, b, _] = span.color.to_array();
            let flags = NOTE | if span.last - span.first <= 3 { THIN } else { 0 };
            for row in from.max(first)..to.min(end) {
                let start = if from == span.first { (row - from).min(3) as u8 | OWN_START } else { FAR };
                let stop = if to == span.last { ((to - 1 - row).min(3) as u8) << 2 } else { FAR << 2 };
                cells[(row - first) as usize] = [r, g, b, start | stop | flags];
            }
        };
        for p in &self.pieces { fill(p.span, p.from, p.to); }
        // The front note goes on past what has been seen: its end, or the note that cuts it, is farther
        // than a border reaches.
        if let Some(&span) = self.sounding.last() { fill(span, self.from, u64::MAX); }
        self.pieces.retain(|p| p.to > end);
    }
}

struct Shared {
    /// The row at the keyboard line.
    now: AtomicU64,
    stop: AtomicBool,
}

/// One painted strip: a song in its colours on one row grid.
struct Strip {
    id: u64,
    song: VisualSong,
    grid: RowGrid,
    /// Finished rows, oldest first; `head` is where they end and `tail` where those let go end.
    rows: VecDeque<Arc<Rows>>,
    head: u64,
    tail: u64,
    behind: u64,
    received: mpsc::Receiver<Rows>,
    shared: Arc<Shared>,
    painter: std::thread::Thread,
}

impl Drop for Strip {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.painter.unpark();
    }
}

impl Strip {
    /// Starts painting at row `now` for a view of `view` rows, in a ring of `ring` rows.
    fn new(song: &VisualSong, grid: RowGrid, now: u64, view: usize, ring: usize) -> Self {
        static IDS: AtomicU64 = AtomicU64::new(1);
        let spare = ring.saturating_sub(view);
        let behind = ((BEHIND_US / grid.px) as usize).min(spare / 4);
        let ahead = (view + ((AHEAD_US / grid.px) as usize).max(256)).min(ring - behind);
        let shared = Arc::new(Shared { now: AtomicU64::new(now), stop: AtomicBool::new(false) });
        let (sender, received) = mpsc::channel();
        let (theirs, painted) = (shared.clone(), song.clone());
        let handle = std::thread::Builder::new().name("note-painter".into())
            .spawn(move || paint(&painted, grid, now, view as u64, ahead as u64, &theirs, &sender))
            .expect("note painter");
        Self { id: IDS.fetch_add(1, Ordering::Relaxed), song: song.clone(), grid, rows: VecDeque::new(), head: now, tail: now,
            behind: behind as u64, received, shared, painter: handle.thread().clone() }
    }

    fn same_song(&self, song: &VisualSong) -> bool { Arc::ptr_eq(&self.song.data, &song.data) }

    fn same_look(&self, song: &VisualSong, grid: RowGrid) -> bool {
        self.grid == grid && Arc::ptr_eq(&self.song.colors, &song.colors)
    }

    /// Whether the painter gets to `row` soonest by carrying on. Far behind it is quicker from the
    /// seek index; without one, reading on costs less than starting the song over.
    fn reaches(&self, row: u64) -> bool {
        let far = crate::SEEK_RESET_US as f64 / self.grid.px;
        row >= self.tail && (row <= self.head + far as u64 || self.song.data.seek.get().is_none())
    }

    fn receive(&mut self) {
        while let Ok(rows) = self.received.try_recv() {
            self.head = rows.end();
            self.rows.push_back(Arc::new(rows));
        }
    }

    /// Lets go of the rows well behind `row` and has the painter follow it.
    fn follow(&mut self, row: u64) {
        while self.rows.front().is_some_and(|r| r.end() + self.behind <= row) {
            self.tail = self.rows.pop_front().unwrap().end();
        }
        self.shared.now.store(row, Ordering::Release);
        self.painter.unpark();
    }
}

/// The strips of the view on screen: the one shown, and one being painted to take its place.
#[derive(Default)]
pub struct Strips {
    shown: Option<Strip>,
    next: Option<Strip>,
    /// The row at the keyboard line in the last frame, and the rows that passed it since the one before.
    row: u64,
    passed: u64,
    /// The song time asked for in the last frame.
    now_us: u64,
    /// A seek went past the rows painted: the strip shown stands still until the next takes its place.
    left: bool,
}

impl Strips {
    pub fn clear(&mut self) { *self = Self::default(); }

    /// This frame's picture: `view` rows of `grid` from `now_us` on. `None` until the first rows of a
    /// song are painted. `ring`: rows the GPU keeps (more than `view`).
    pub fn frame(&mut self, song: &VisualSong, grid: RowGrid, now_us: u64, view: usize, ring: usize) -> Option<gpu::Film> {
        let now = grid.row_at(now_us);
        for strips in [&mut self.shown, &mut self.next] {
            if strips.as_ref().is_some_and(|s| !s.same_song(song)) { *strips = None; }
            if let Some(s) = strips { s.receive(); }
        }
        let jumped = now_us.abs_diff(std::mem::replace(&mut self.now_us, now_us)) > JUMP_US;
        if jumped && song.data.seek.get().is_some() {
            self.left |= self.shown.as_ref().is_some_and(|s| now + view as u64 > s.head);
        }
        let left = self.left;
        let fits = |s: &Strip| s.same_look(song, grid) && s.reaches(now);
        if !left && self.shown.as_ref().is_some_and(fits) {
            self.next = None;
        } else {
            // One finished for another place or look is still newer than the one shown: while the
            // timeline or the note speed is dragged the picture keeps up as fast as strips can be painted.
            if self.next.as_ref().is_some_and(|s| !s.rows.is_empty()) {
                self.shown = self.next.take();
                (self.row, self.left) = (u64::MAX, false);
            }
            if self.next.is_none() && (self.left || !self.shown.as_ref().is_some_and(fits)) {
                self.next = Some(Strip::new(song, grid, now, view, ring));
            }
        }
        if let Some(next) = &mut self.next {
            let row = next.grid.row_at(now_us);
            if next.reaches(row) { next.follow(row); }
        }
        let shown = self.shown.as_mut()?;
        let row = shown.grid.row_at(now_us);
        // Out of its reach (a seek): it stands still until the next one is ready.
        let last = self.row;
        let row = if !self.left && shown.reaches(row) { row } else if last == u64::MAX { shown.tail } else { last };
        self.row = row;
        // (a jump lights only what sounds where it lands)
        self.passed = row.checked_sub(last).filter(|&n| n as f64 * shown.grid.px <= 100e3).unwrap_or(0);
        shown.follow(row);
        Some(gpu::Film { strip: shown.id, rows: shown.rows.iter().cloned().collect(), row, ring,
            end: row.saturating_sub(shown.behind) + ring as u64, scale: (grid.px / shown.grid.px) as f32 })
    }

    /// How far past the view's far edge rows are painted, in song ms: below 0, notes are missing there.
    pub fn ahead_ms(&self, view: usize) -> f32 {
        self.shown.as_ref().map_or(0.0, |s| ((s.head as f64 - (self.row + view as u64) as f64) * s.grid.px / 1e3) as f32)
    }

    /// The keys lit at the keyboard line, and their colours: by the newest note that began since the last
    /// frame (one shorter than a frame would be missed otherwise), else by the one there.
    pub fn lit(&self) -> ([bool; KEYS], [Color32; KEYS]) {
        let (mut lit, mut colors) = ([false; KEYS], [Color32::TRANSPARENT; KEYS]);
        let Some(strip) = &self.shown else { return (lit, colors) };
        let mut light = |key: usize, c: &[u8; 4]| (lit[key], colors[key]) = (true, Color32::from_rgb(c[0], c[1], c[2]));
        let (from, mut began) = (self.row + 1 - self.passed, [false; KEYS]);
        for rows in strip.rows.iter().rev().filter(|r| r.first <= self.row && r.end() >= from) {
            let (lo, hi) = ((from.max(rows.first) - rows.first) as usize, (rows.end().min(self.row + 1) - rows.first) as usize);
            for (key, cells) in rows.texels.chunks(rows.count).enumerate() {
                if began[key] { continue; }
                if let Some(c) = cells[lo..hi].iter().rev().find(|c| c[3] & (NOTE | OWN_START | FAR) == NOTE | OWN_START) {
                    began[key] = true;
                    light(key, c);
                } else if rows.end() > self.row && cells[hi - 1][3] & NOTE != 0 {
                    light(key, &cells[hi - 1]);
                }
            }
        }
        (lit, colors)
    }
}

/// The painter thread: paints rows from `start` on, keeping up to `ahead` past the playhead. The first
/// rows it sends fill the view.
fn paint(song: &VisualSong, grid: RowGrid, start: u64, view: u64, ahead: u64, shared: &Shared, out: &mpsc::Sender<Rows>) {
    let data = &song.data;
    let tempo = &data.tempo;
    let us = |row: u64| (row as f64 * grid.px) as u64;
    let mut resume = data.seek.get().and_then(|index| index.resume(tempo.time_to_tick(us(start))));
    let mut readers = resume.as_ref().map_or_else(|| vec![TrackReader::default(); data.midi.tracks.len()], |r| r.readers.to_vec());
    let enabled = crate::render_tracks(data);
    let mut keys: Vec<KeyPainter> = (0..KEYS).map(|_| KeyPainter::default()).collect();
    let step = STEP_US.min(MAX_STEP_ROWS * grid.px).max(grid.px).ceil() as u64;
    // Rows are painted up to `done`, notes read up to `read` (µs).
    let (mut done, mut read, mut first) = (start, us(start), true);
    while !shared.stop.load(Ordering::Acquire) {
        let now = shared.now.load(Ordering::Acquire).max(start);
        if done >= now + ahead {
            std::thread::park_timeout(Duration::from_millis(50));
            continue;
        }
        // Behind the clock: what has ended is not read into notes, and the rows gone by are skipped.
        done = done.max(now);
        let reach = read.max(us(now)) + if first { us(view + BORDER_ROWS + 1).max(step) } else { step };
        let end_tick = tempo.time_to_tick(reach);
        // Notes still to come begin at `end_tick` or later (a microsecond off, see `tick_to_time_approx`).
        let seen = if reach >= tempo.duration_us() { reach } else { tempo.tick_to_time_with_cache(end_tick, &mut 0) };
        let horizon = grid.first_row(seen.saturating_sub(2));
        crate::decode_pool().install(|| {
            let (notes, _) = crate::decode_keys(data, &mut readers, us(now), reach, Some(&enabled), resume.take().as_ref());
            keys.par_iter_mut().zip(notes).for_each(|(key, notes): (&mut KeyPainter, Vec<NoteSegment>)| {
                for n in &notes {
                    if let Some((first, last)) = grid.rows(n) { key.add(Span { first, last, color: song.color_for(n) }); }
                }
                key.run_to(horizon);
            });
        });
        read = reach;
        let to = horizon.saturating_sub(BORDER_ROWS);
        // The first rows wait until they fill the view.
        if first && to < done + view { continue; }
        while done < to {
            let count = (to - done).min(if first { view } else { MAX_STEP_ROWS as u64 }) as usize;
            let mut texels = vec![[0; 4]; count * KEYS];
            crate::decode_pool().install(|| texels.par_chunks_mut(count).zip(&mut keys).for_each(|(cells, key)| key.paint(done, cells)));
            if out.send(Rows { first: done, count, texels }).is_err() { return; }
            (done, first) = (done + count as u64, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::overlapping_song;

    /// Frames until the view is painted (the painter runs on its own time).
    fn settled(strips: &mut Strips, song: &VisualSong, grid: RowGrid, now: u64, view: usize, ring: usize) -> gpu::Film {
        for _ in 0..5000 {
            let film = strips.frame(song, grid, now, view, ring);
            let ready = |f: &gpu::Film| f.scale == 1.0 && f.row == grid.row_at(now) && f.rows.last().is_some_and(|r| r.end() >= f.row + view as u64);
            if let Some(film) = film.filter(ready) { return film; }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the strip never covered the view at {now}");
    }

    /// What the notes themselves give: the old way of drawing flat views, frame by frame.
    struct Reference { visible: crate::VisibleNotes, instances: Arc<gpu::InstanceRing> }

    impl Reference {
        fn new(mode: u32) -> Self {
            let mut visible = crate::VisibleNotes::default();
            visible.row_mode = mode;
            Self { visible, instances: Arc::default() }
        }

        fn frame(&mut self, song: &VisualSong, now: u64, speed: f32, view: u32) -> (gpu::NoteView, [bool; KEYS], [Color32; KEYS]) {
            let now = crate::snap_to_row(now, speed, view);
            // (a little past the view: notes come in a whole tick at a time)
            let end = now + (speed as f64 * 1e6) as u64 + 5_000;
            let v = &mut self.visible;
            v.set_snap(Some(RowGrid::new(speed, view, v.row_mode)), true);
            for _ in 0..5000 {
                v.advance(&song.data, now, end, 0);
                if v.through >= end || v.worker.as_ref().is_some_and(|w| w.pending.is_some()) { break; }
                std::thread::sleep(Duration::from_millis(1));
            }
            let (lit, colors) = crate::build_note_instances(song, v, now, end, speed, view, true, crate::Perspective::OFF, &mut self.instances);
            (gpu::NoteView { row_mode: v.row_mode, ..gpu::NoteView::vertical(speed, now, -1.0, 2) }, lit, colors)
        }
    }

    /// The view's cells, with the borders the grid shader gives sounding notes at the keyboard line.
    fn cells(film: &gpu::Film, view: usize) -> Vec<[u8; 4]> {
        let mut out = vec![[0; 4]; view * KEYS];
        for rows in &film.rows {
            for (key, cells) in rows.texels.chunks(rows.count).enumerate() {
                for (r, &[red, green, blue, a]) in cells.iter().enumerate() {
                    let Some(at) = (rows.first + r as u64).checked_sub(film.row).map(|a| a as usize).filter(|&a| a < view) else { continue };
                    let start = if a & OWN_START != 0 { (a & 3).min(at.min(3) as u8) } else { a & 3 };
                    out[key * view + at] = [red, green, blue, start | a & (FAR << 2 | THIN | NOTE)];
                }
            }
        }
        out
    }

    #[test]
    fn the_strip_shows_what_drawing_the_notes_shows() {
        let mut compared = 0;
        for (mode, speed, view, tracks, notes, seed) in [(1, 0.5, 300, 3, 250, 5), (2, 0.5, 100, 8, 400, 9), (1, 2.0, 200, 12, 900, 77), (2, 3.0, 64, 16, 1500, 3), (1, 0.05, 256, 4, 300, 21), (1, 4.0, 3000, 6, 700, 13)] {
            let song = overlapping_song(tracks, notes, seed);
            let grid = RowGrid::new(speed, view as u32, mode);
            let (mut strips, mut old) = (Strips::default(), Reference::new(mode));
            let mut now = 0u64;
            let mut jumped = false;
            while now < 5_000_000 {
                let film = settled(&mut strips, &song, grid, now, view, view * 4 + 300);
                let (picture, lit, colors) = old.frame(&song, now, speed, view as u32);
                let (mut got, mut want) = (cells(&film, view), gpu::grid_cells(&old.instances, picture, 100, view));
                // The one difference meant: drawing the notes ends one that comes in over the far edge there.
                for (i, c) in got.iter_mut().chain(&mut want).enumerate() { if i % view + 3 >= view { c[3] &= !(FAR << 2); } }
                if let Some(i) = (0..got.len()).find(|&i| got[i] != want[i]) {
                    let near = |v: &[[u8; 4]]| v[i.saturating_sub(4)..(i + 5).min(v.len())].to_vec();
                    panic!("mode {mode} speed {speed} now {now}: key {} row {}\n got {:?}\nwant {:?}", i / view, i % view, near(&got), near(&want));
                }
                compared += want.iter().filter(|c| c[3] & NOTE != 0).count();
                let (l, c) = strips.lit();
                for key in 0..KEYS { assert_eq!((l[key], c[key]), (lit[key], colors[key]), "mode {mode} speed {speed} now {now} key {key}"); }
                // A stall or a seek ahead in the middle; otherwise uneven frames.
                now += if now > 1_000_000 && !jumped { jumped = true; 1_700_000 } else { 11_000 + now % 29_000 };
            }
        }
        assert!(compared > 100_000, "{compared} cells had notes");
    }

    /// The same pixels as the notes drawn as they were, with the ring going round several times, both
    /// ways up and sideways.
    #[test]
    fn a_scrolled_ring_draws_the_same_pixels() {
        let Ok(mut gpu) = gpu::Offscreen::new(96, 96) else { eprintln!("no GPU, skipped"); return };
        let song = overlapping_song(6, 400, 11);
        let (view, speed, ring) = (96usize, 0.4f32, 400usize);
        let grid = RowGrid::new(speed, view as u32, 1);
        let mut keys = [gpu::KeyPosition { left: 0.0, right: 0.0, _pad0: 0.0, _pad1: 0.0 }; 256];
        for (k, c) in crate::key_columns(true, 58, 63).iter().enumerate() { (keys[k].left, keys[k].right) = *c; }
        let (mut strips, mut old) = (Strips::default(), Reference::new(1));
        let (mut a, mut b, mut lit, mut rounds) = (Vec::new(), Vec::new(), 0, 0);
        for frame in 0..60u64 {
            let now = 200_000 + frame * 70_000;
            let film = settled(&mut strips, &song, grid, now, view, ring);
            rounds = rounds.max(film.row / ring as u64);
            let (picture, ..) = old.frame(&song, now, speed, view as u32);
            for (flat_mode, direction_sign, horizontal) in [(2, -1.0, false), (0, 1.0, false), (2, -1.0, true), (1, 1.0, true)] {
                let picture = gpu::NoteView { flat_mode, direction_sign, horizontal, ..picture };
                gpu.render_film(&film, picture, &keys, [0, 0, 96, 96], &mut a);
                gpu.render(&[gpu::LayerDraw { instances: old.instances.clone(), view: picture }], &keys, [0, 0, 96, 96], [0, 0, 0], &mut b);
                for i in 0..96 * 96 {
                    let (x, y) = (i % 96, i / 96);
                    // Rows from the keyboard line; the last 3 may lack a border (see the test above).
                    let along = match (horizontal, direction_sign > 0.0) { (true, false) => x, (true, true) => 95 - x, (false, true) => y, (false, false) => 95 - y };
                    if along >= 93 { continue; }
                    assert_eq!(a[i * 4..i * 4 + 3], b[i * 4..i * 4 + 3], "frame {frame} mode {flat_mode} {direction_sign} {horizontal} at {x},{y}");
                    lit += (a[i * 4..i * 4 + 3] != [0, 0, 0]) as usize;
                }
            }
        }
        assert!(lit > 100_000 && rounds >= 2, "{lit} pixels, {rounds} rounds");
    }

    /// While another strip is painted the picture stands, and it is never the new view's rows in the old
    /// strip's place; a new note speed stretches the old one until then.
    #[test]
    fn the_old_picture_stays_up_until_the_new_one_is_painted() {
        let song = overlapping_song(4, 300, 2);
        let (view, ring) = (200usize, 1000usize);
        let grid = RowGrid::new(1.0, view as u32, 1);
        let mut strips = Strips::default();
        let film = settled(&mut strips, &song, grid, 3_000_000, view, ring);
        // Back to the start: the first frame can't have it yet.
        let held = strips.frame(&song, grid, 0, view, ring).unwrap();
        if held.strip == film.strip { assert_eq!(held.row, film.row); }
        let back = settled(&mut strips, &song, grid, 0, view, ring);
        assert!(back.strip != film.strip && back.row == 0);
        // Twice the note speed: each pixel covers two of the old rows.
        let faster = RowGrid::new(2.0, view as u32, 1);
        let stretched = strips.frame(&song, faster, 100_000, view, ring).unwrap();
        if stretched.strip == back.strip { assert_eq!((stretched.scale, stretched.row), (2.0, grid.row_at(100_000))); }
        assert_eq!(settled(&mut strips, &song, faster, 100_000, view, ring).scale, 1.0);
        // Another song never shows the last one's notes.
        let other = overlapping_song(1, 5, 1);
        let first = strips.frame(&other, faster, 100_000, view, ring);
        assert!(first.is_none_or(|f| f.strip != stretched.strip && f.strip != back.strip));
    }

    /// Dragging the timeline back moves the picture on the way, not only once it is let go.
    #[test]
    fn dragging_back_shows_the_way_there() {
        let song = overlapping_song(4, 600, 7);
        let (view, ring) = (200usize, 2000usize);
        let grid = RowGrid::new(0.5, view as u32, 1);
        let mut strips = Strips::default();
        let start = settled(&mut strips, &song, grid, 4_000_000, view, ring).row;
        let mut seen = Vec::new();
        for frame in 1..=200u64 {
            let film = strips.frame(&song, grid, 4_000_000 - frame * 15_000, view, ring).unwrap();
            assert!(film.rows.last().is_some_and(|r| r.end() >= film.row + view as u64), "frame {frame}: the picture has a gap");
            seen.push(film.row);
            std::thread::sleep(Duration::from_millis(2));
        }
        seen.dedup();
        assert!(seen.len() > 5 && seen.iter().all(|&r| r <= start), "{} pictures", seen.len());
    }

    /// A jump ahead, past what is painted, keeps the old picture up until the new one is whole.
    #[test]
    fn a_jump_ahead_never_shows_a_gap() {
        let song = overlapping_song(4, 600, 7);
        assert!(song.data.seek.set(crate::seek::SeekIndex::build_with(&song.data, 400).unwrap()).is_ok());
        let (view, ring) = (200usize, 1300usize);
        let grid = RowGrid::new(0.1, view as u32, 1);
        let mut strips = Strips::default();
        for now in [0u64, 900_000, 1_500_000, 4_500_000] {
            for _ in 0..200 {
                let Some(film) = strips.frame(&song, grid, now, view, ring) else { continue };
                assert!(film.rows.last().is_some_and(|r| r.end() >= film.row + view as u64), "at {now}: the picture has a gap");
            }
            settled(&mut strips, &song, grid, now, view, ring);
        }
    }
}
