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
use std::time::{Duration, Instant};

use eframe::egui::Color32;
use rayon::prelude::*;

use crate::parser::{ChordReader, Moment, Place};
use crate::{gpu, song::SongData, NoteSegment, RowGrid, VisualSong, KEYS};

/// How far ahead rows are painted, if the ring has room (song µs).
const AHEAD_US: f64 = 10e6;
/// Painted rows kept behind the playhead: pausing can step the clock back a little.
const BEHIND_US: f64 = 250e3;
/// The painter's step: small, so that rows keep coming while it gets little CPU.
const STEP_US: f64 = 50e3;
const MAX_STEP_ROWS: f64 = 512.0;
/// Parts the tracks are read in: some more than there are threads, as they are never even.
const GROUPS: usize = 16;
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
    /// The lowest and highest key with a note here.
    pub used: Option<(u8, u8)>,
}

impl Rows {
    pub fn end(&self) -> u64 { self.first + self.count as u64 }

    fn new(first: u64, count: usize, texels: Vec<[u8; 4]>) -> Self {
        let mut used = None;
        for (key, cells) in texels.chunks(count).enumerate() {
            if cells.iter().any(|c| c[3] & NOTE != 0) { used = Some((used.map_or(key as u8, |u: (u8, u8)| u.0), key as u8)); }
        }
        Self { first, count, texels, used }
    }
}

/// The rows from which to which the note in front at row `at` of `key` shows, as far as `rows` go; empty if none does.
pub fn shown_around(rows: &[Arc<Rows>], key: usize, at: u64) -> (u64, u64) {
    let i = rows.partition_point(|r| r.end() <= at);
    let line = |r: &'_ Rows| (key * r.count, r.count);
    let Some(here) = rows.get(i).filter(|r| r.first <= at && key * r.count < r.texels.len()) else { return (at, at) };
    let cell = here.texels[line(here).0 + (at - here.first) as usize];
    if cell[3] & NOTE == 0 { return (at, at); }
    // Whether the same piece of a note goes on from one row to the next: neither ends, and it doesn't begin there.
    let joined = |a: &[u8; 4], b: &[u8; 4]| a[3] & NOTE != 0 && b[3] & NOTE != 0 && a[..3] == b[..3]
        && a[3] & FAR << 2 != 0 && b[3] & (OWN_START | FAR) != OWN_START;
    let (mut from, mut next) = (at, cell);
    'back: for r in rows[..=i].iter().rev() {
        let (start, count) = line(r);
        for c in r.texels[start..start + count.min((at - r.first) as usize)].iter().rev() {
            if !joined(c, &next) { break 'back; }
            (from, next) = (from - 1, *c);
        }
    }
    (from, shown_until(rows, key, at))
}

/// The row up to which what shows at row `at` of `key` goes on.
pub fn shown_until(rows: &[Arc<Rows>], key: usize, at: u64) -> u64 {
    let (mut to, mut last) = (at, None::<[u8; 4]>);
    for r in &rows[rows.partition_point(|r| r.end() <= at)..] {
        for c in &r.texels[key * r.count + at.saturating_sub(r.first) as usize..(key + 1) * r.count] {
            let goes_on = match last { None => c[3] & NOTE != 0, Some(l) => c[3] & NOTE != 0 && c[..3] == l[..3]
                && l[3] & FAR << 2 != 0 && c[3] & (OWN_START | FAR) != OWN_START };
            if !goes_on { return to; }
            (to, last) = (to + 1, Some(*c));
        }
    }
    to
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

/// Time the painter has spent, by stage, and the notes it went through (`--benchmark-strip`).
#[derive(Clone, Copy)]
enum Stage { Read, Stack, Paint }

struct Profile { ns: [AtomicU64; 3], read: AtomicU64, kept: AtomicU64 }

static PROFILE: Profile = Profile { ns: [const { AtomicU64::new(0) }; 3], read: AtomicU64::new(0), kept: AtomicU64::new(0) };

impl Profile {
    fn add(&self, stage: Stage, since: Instant) {
        self.ns[stage as usize].fetch_add(since.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Stage times (ns), then notes read and those of them that may show, since the last call.
    fn take(&self) -> ([u64; 3], [u64; 2]) {
        let take = |n: &AtomicU64| n.swap(0, Ordering::Relaxed);
        (std::array::from_fn(|i| take(&self.ns[i])), [take(&self.read), take(&self.kept)])
    }
}

/// A note among those that begin at the same row of a key.
#[derive(Clone, Copy, Default)]
struct Cell {
    /// When it begins, in µs from `Cells::base` on, plus 1. 0: there is no note.
    start: u32,
    /// The row it ends before, from `Cells::first` on.
    last: u32,
    /// The track, and the channel in the low 4 bits.
    track: u32,
    /// Where in `Cells::more` the note behind it is, plus 1.
    behind: u32,
}

/// The notes a group of tracks begins in one step, by row and key. Of notes that begin at the same row the
/// later one is in front, so one that ends no later than a note in front of it never shows, and is not kept:
/// dense songs begin many times more notes than there are cells, and all but a few leave here at once.
#[derive(Default)]
struct Cells {
    first: u64,
    base: u64,
    rows: usize,
    keys: usize,
    /// The front note of each cell, row after row.
    front: Vec<Cell>,
    more: Vec<Cell>,
    /// The keys that have notes.
    used: Vec<bool>,
    /// Notes from before `first` that still sound (after a seek, or when the painter fell behind).
    early: Vec<NoteSegment>,
}

impl Cells {
    fn begin(&mut self, grid: RowGrid, first: u64, rows: usize, keys: usize) {
        if self.used.contains(&true) || (self.rows, self.keys) != (rows, keys) {
            self.front.clear();
            self.front.resize(rows * keys, Cell::default());
            self.used.clear();
            self.used.resize(keys, false);
            self.more.clear();
        }
        self.early.clear();
        (self.first, self.rows, self.keys) = (first, rows, keys);
        self.base = (first.saturating_sub(1) as f64 * grid.px) as u64;
    }

    /// Adds a note of the same or a later track than all before it, on each of `keys`.
    #[inline]
    fn add(&mut self, note: NoteSegment, rows: (u64, u64), keys: impl Iterator<Item = u8>) {
        if rows.0 < self.first {
            self.early.extend(keys.map(|pitch| NoteSegment { pitch, ..note }));
            return;
        }
        let row = ((rows.0 - self.first) as usize).min(self.rows - 1);
        let cell = Cell {
            start: (note.start_us - self.base) as u32 + 1,
            last: (rows.1 - self.first).min(u32::MAX as u64) as u32,
            track: note.source << 4 | note.channel as u32,
            behind: 0,
        };
        for key in keys {
            self.used[key as usize] = true;
            let front = &mut self.front[row * self.keys + key as usize];
            if front.start == 0 || front.behind == 0 && front.start <= cell.start && front.last <= cell.last {
                *front = cell;
            } else if front.start <= cell.start || front.last < cell.last {
                self.add_among(row * self.keys + key as usize, cell);
            }
        }
    }

    /// From front to back the notes of a cell begin earlier and end later.
    fn add_among(&mut self, at: usize, mut cell: Cell) {
        // The notes in front of it.
        let (mut before, mut next) = (None, self.front[at]);
        let mut here = 0; // where `next` is in `more`, plus 1; 0 in `front`
        while next.start > cell.start {
            if next.last >= cell.last { return; }
            (before, here) = (Some(here), next.behind);
            if here == 0 { break; }
            next = self.more[here as usize - 1];
        }
        // Those behind it that it hides.
        let mut left = before.is_none() || here != 0;
        while left && next.last <= cell.last {
            here = next.behind;
            left = here != 0;
            if left { next = self.more[here as usize - 1]; }
        }
        if left && here == 0 {
            self.more.push(next); // it was in `front`
            here = self.more.len() as u32;
        }
        cell.behind = if left { here } else { 0 };
        match before {
            None => self.front[at] = cell,
            Some(before) => {
                self.more.push(cell);
                let new = self.more.len() as u32;
                if before == 0 { self.front[at].behind = new; } else { self.more[before as usize - 1].behind = new; }
            }
        }
    }
}

/// Adds a cell of a later group to `all`, a cell's notes from back to front (see `Cells`).
fn add_cell(all: &mut Vec<Cell>, cell: Cell) {
    let at = all.iter().rposition(|c| c.start <= cell.start).map_or(0, |i| i + 1);
    if all.get(at).is_some_and(|c| c.last >= cell.last) { return; }
    let from = all[..at].iter().rposition(|c| c.last > cell.last).map_or(0, |i| i + 1);
    all.splice(from..at, [cell]);
}

/// A track being read: its number, where it is, and its reader.
type Track = (usize, Place, ChordReader);

/// Reads a group of tracks up to `reach` into `cells`. How many notes that was.
#[allow(clippy::too_many_arguments)]
fn read_tracks(song: &SongData, grid: RowGrid, tracks: &mut [Track],
    now_us: u64, reach: u64, resume: Option<&crate::seek::Resume>, cells: &mut Cells) -> u64 {
    let tempo = &song.tempo;
    let (now_tick, end_tick) = (tempo.time_to_tick(now_us), tempo.time_to_tick(reach));
    let mut read = 0;
    for (track, place, reader) in tracks {
        let track = *track;
        let data = song.midi.track(track);
        let (mut at_start, mut at_end) = (crate::tempo::TempoHint::default(), crate::tempo::TempoHint::default());
        // A note (its key comes later) and its rows, if it isn't over yet.
        let mut note = |tick: u64, ch: u8, dur: Option<u32>| {
            if dur.is_some_and(|d| tick + (d as u64) < now_tick) { return None; }
            let end_us = dur.map_or_else(|| tempo.duration_us(), |d| tempo.tick_to_time_with_cache(tick + d as u64, &mut at_end));
            if end_us + crate::NOTE_HOLD_MICROS <= now_us { return None; }
            let note = NoteSegment { source: track as u32, start_us: tempo.tick_to_time_with_cache(tick, &mut at_start), end_us,
                track: song.midi.track_origin[track] as u16, channel: ch, pitch: 0 };
            Some((note, grid.rows(&note)?))
        };
        for long in resume.iter().flat_map(|r| r.long[track].iter().take_while(|n| n.tick < r.before)) {
            if let Some((n, rows)) = note(long.tick, long.ch, long.dur()) { cells.add(n, rows, std::iter::once(long.key)); }
        }
        // (nothing new in most of the 60,000 tracks of some songs)
        if place.next_tick(data).is_none_or(|t| t >= end_tick) { continue; }
        reader.read_to(data, place, end_tick, |tick, moment| {
            let Moment::Chords(chords) = moment else { return true };
            for c in chords {
                read += c.notes();
                if let Some((n, rows)) = note(tick, c.ch(), c.dur()) { cells.add(n, rows, c.keys()); }
            }
            true
        });
    }
    read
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
    ahead: u64,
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
    fn new(song: &VisualSong, grid: RowGrid, now: u64, view: usize, ring: usize, part: &Part) -> Self {
        static IDS: AtomicU64 = AtomicU64::new(1);
        let spare = ring.saturating_sub(view);
        let behind = ((BEHIND_US / grid.px) as usize).min(spare / 4);
        let ahead = (view + ((AHEAD_US / grid.px) as usize).max(256)).min(ring - behind);
        let shared = Arc::new(Shared { now: AtomicU64::new(now), stop: AtomicBool::new(false) });
        let (sender, received) = mpsc::channel();
        let (theirs, painted, part) = (shared.clone(), song.clone(), part.clone());
        let handle = std::thread::Builder::new().name("note-painter".into())
            .spawn(move || paint(&painted, grid, now, view as u64, ahead as u64, &part, &theirs, &sender))
            .expect("note painter");
        Self { id: IDS.fetch_add(1, Ordering::Relaxed), song: song.clone(), grid, rows: VecDeque::new(), head: now, tail: now,
            behind: behind as u64, ahead: ahead as u64, received, shared, painter: handle.thread().clone() }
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
        // (it looks by itself every 50 ms: waking 64 of them every frame would cost more than the frame)
        if self.head < row + self.ahead / 2 { self.painter.unpark(); }
    }
}

/// What a strip shows of its song.
#[derive(Clone)]
pub struct Part {
    /// The tracks in it; `None`: all.
    pub tracks: Option<Arc<[bool]>>,
    /// Parts its tracks are read in at the same time.
    pub groups: usize,
}

impl Default for Part { fn default() -> Self { Self { tracks: None, groups: GROUPS } } }

/// The strips of the view on screen: the one shown, and one being painted to take its place.
#[derive(Default)]
pub struct Strips {
    part: Part,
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
    pub fn of(part: Part) -> Self { Self { part, ..Self::default() } }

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
                self.next = Some(Strip::new(song, grid, now, view, ring, &self.part));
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
            end: row.saturating_sub(shown.behind) + ring as u64, scale: (grid.px / shown.grid.px) as f32, lead: 0, lit: Vec::new(), keys: (0, (KEYS - 1) as u8) })
    }

    /// How far past the view's far edge rows are painted, in song ms: below 0, notes are missing there.
    pub fn ahead_ms(&self, view: usize) -> f32 {
        self.shown.as_ref().map_or(0.0, |s| ((s.head as f64 - (self.row + view as u64) as f64) * s.grid.px / 1e3) as f32)
    }

    /// The keys lit at the keyboard line, those struck (a note began on them since the last frame), and the
    /// colours: of the newest note that began (one shorter than a frame would be missed otherwise), else of the one there.
    pub fn lit(&self) -> ([bool; KEYS], [bool; KEYS], [Color32; KEYS]) {
        let (mut lit, mut colors) = ([false; KEYS], [Color32::TRANSPARENT; KEYS]);
        let Some(strip) = &self.shown else { return (lit, lit, colors) };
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
        (lit, began, colors)
    }
}

/// The painter thread: paints rows from `start` on, keeping up to `ahead` past the playhead. The first
/// rows it sends fill the view.
#[allow(clippy::too_many_arguments)]
fn paint(song: &VisualSong, grid: RowGrid, start: u64, view: u64, ahead: u64, part: &Part, shared: &Shared, out: &mpsc::Sender<Rows>) {
    let data = &song.data;
    let tempo = &data.tempo;
    let us = |row: u64| (row as f64 * grid.px) as u64;
    let mut resume = data.seek.get().and_then(|index| index.resume(tempo.time_to_tick(us(start))));
    // (each track keeps its reader: one that lost its place reads the chunk again up to there)
    let enabled = part.tracks.as_deref().map_or_else(|| crate::render_tracks(data), <[bool]>::to_vec);
    let mut tracks: Vec<Track> = (0..data.midi.tracks.len()).filter(|&i| enabled[i])
        .map(|i| (i, resume.as_ref().map_or_else(Place::default, |r| r.readers[i]), ChordReader::default())).collect();
    let mut groups = Vec::new();
    let width = if song.pitch_max < 128 { 128 } else { KEYS };
    let mut keys: Vec<KeyPainter> = (0..KEYS).map(|_| KeyPainter::default()).collect();
    let step = STEP_US.min(MAX_STEP_ROWS * grid.px).max(grid.px).ceil() as u64;
    // Rows are painted up to `done`, notes read up to `read` (µs).
    let (mut done, mut read, mut first) = (start, us(start), true);
    // Notes still to come begin at this row or later.
    let mut horizon = 0;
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
        // Notes still to come begin at `end_tick` or later.
        let seen = if reach >= tempo.duration_us() { reach } else { tempo.tick_to_time_with_cache(end_tick, &mut Default::default()) };
        let from = horizon.max(grid.first_row(us(now).saturating_sub(2)));
        horizon = grid.first_row(seen.saturating_sub(2));
        let rows = (grid.first_row(seen) + 2).saturating_sub(from).max(1) as usize;
        crate::decode_pool().install(|| {
            let began = Instant::now();
            let resume = resume.take();
            let size = tracks.len().div_ceil(part.groups).max(1);
            groups.resize_with(tracks.len().div_ceil(size), Cells::default);
            let scanned: u64 = tracks.par_chunks_mut(size).zip(&mut groups).map(|(tracks, cells)| {
                cells.begin(grid, from, rows, width);
                read_tracks(data, grid, tracks, us(now), reach, resume.as_ref(), cells)
            }).sum();
            PROFILE.add(Stage::Read, began);
            PROFILE.read.fetch_add(scanned, Ordering::Relaxed);
            let began = Instant::now();
            let mut early: Vec<NoteSegment> = groups.iter().flat_map(|g| g.early.iter().copied()).collect();
            early.sort_by_key(|n| (n.pitch, n.start_us)); // stable: ties keep track order
            keys[..width].par_iter_mut().enumerate().for_each(|(k, key)| {
                let color = |track: u32| song.color_for(&NoteSegment { start_us: 0, end_us: 0, source: track >> 4,
                    track: data.midi.track_origin[track as usize >> 4] as u16, channel: track as u8 & 15, pitch: k as u8 });
                let mut kept = 0;
                for n in &early[early.partition_point(|n| (n.pitch as usize) < k)..early.partition_point(|n| n.pitch as usize <= k)] {
                    if let Some((first, last)) = grid.rows(n) { key.add(Span { first, last, color: song.color_for(n) }); }
                }
                let used: Vec<&Cells> = groups.iter().filter(|g| g.used[k]).collect();
                let (mut all, mut deep) = (Vec::new(), Vec::new());
                for row in 0..if used.is_empty() { 0 } else { rows } {
                    for g in &used {
                        let mut cell = g.front[row * width + k];
                        if cell.start == 0 { continue; }
                        while cell.behind != 0 {
                            deep.push(cell);
                            cell = g.more[cell.behind as usize - 1];
                        }
                        add_cell(&mut all, cell);
                        while let Some(cell) = deep.pop() { add_cell(&mut all, cell); }
                    }
                    kept += all.len() as u64;
                    for c in all.drain(..) {
                        key.add(Span { first: from + row as u64, last: from + c.last as u64, color: color(c.track) });
                    }
                }
                key.run_to(horizon);
                PROFILE.kept.fetch_add(kept, Ordering::Relaxed);
            });
            if first { groups.clear(); } // the first step has many times more rows than the others
            PROFILE.add(Stage::Stack, began);
        });
        read = reach;
        let to = horizon.saturating_sub(BORDER_ROWS);
        // The first rows wait until they fill the view.
        if first && to < done + view { continue; }
        while done < to {
            let count = (to - done).min(if first { view } else { MAX_STEP_ROWS as u64 }) as usize;
            let began = Instant::now();
            let mut texels = vec![[0; 4]; count * width];
            crate::decode_pool().install(|| texels.par_chunks_mut(count).zip(&mut keys).for_each(|(cells, key)| key.paint(done, cells)));
            PROFILE.add(Stage::Paint, began);
            if out.send(Rows::new(done, count, texels)).is_err() { return; }
            (done, first) = (done + count as u64, false);
        }
    }
}

/// `--benchmark-strip <file> [--from t | --last t] [--to t] [--window seconds] [--rows n]`: the painter flat out,
/// with no synth, clock or GPU. How much faster than the song it paints, in all and in its slowest
/// parts, and a hash of the picture.
pub fn run_from_args() -> bool {
    use std::hash::Hasher;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(i) = args.iter().position(|a| a == "--benchmark-strip") else { return false };
    let path = args.get(i + 1).expect("--benchmark-strip needs a file");
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let time = |name: &str| value(name).map(|s| crate::bench::parse_time(s).unwrap());
    let window: f32 = value("--window").map_or(0.17, |s| s.parse().unwrap());
    let view: u32 = value("--rows").map_or(900, |s| s.parse().unwrap());
    let data = crate::song::SongData::load(path, 127, &crate::parser::Progress::default()).unwrap();
    let song = VisualSong::new(data);
    let grid = RowGrid::new(window, view, 1);
    let from_end = |s: u64| song.data.tempo.duration_us().saturating_sub(s);
    let start = grid.row_at(time("--last").map(from_end).or(time("--from")).unwrap_or(0));
    let end = grid.row_at(time("--to").unwrap_or(song.data.tempo.duration_us()).min(song.data.tempo.duration_us()));
    assert!(end > start, "nothing to paint");
    println!("from {:.3} s to {:.3} s", start as f64 * grid.px / 1e6, end as f64 * grid.px / 1e6);
    let shared = Arc::new(Shared { now: AtomicU64::new(start), stop: AtomicBool::new(false) });
    let (sender, received) = mpsc::channel();
    let (theirs, painted) = (shared.clone(), song.clone());
    PROFILE.take();
    let began = Instant::now();
    let painter = std::thread::spawn(move || paint(&painted, grid, start, view as u64, end - start, &Part::default(), &theirs, &sender));
    let (mut picture, mut last, mut steps, mut total) = (Vec::new(), began, Vec::new(), ([0; 3], [0; 2]));
    let (mut painting, mut from) = (began, start);
    while let Ok(rows) = received.recv() {
        let (now, (ns, notes)) = (Instant::now(), PROFILE.take());
        if picture.is_empty() {
            // Getting there from the start of the song, which the app has an index for.
            println!("first rows after {:.0} ms", (now - began).as_secs_f64() * 1e3);
            (painting, from) = (now, rows.end());
        } else {
            steps.push((rows.first, now - last, notes[0]));
            for (sum, v) in total.0.iter_mut().zip(ns) { *sum += v; }
            for (sum, v) in total.1.iter_mut().zip(notes) { *sum += v; }
        }
        shared.now.store(rows.end().min(end), Ordering::Release);
        last = now;
        let done = rows.end() >= end;
        picture.push(rows);
        if done { break; }
    }
    let wall = painting.elapsed().as_secs_f64();
    shared.stop.store(true, Ordering::Release);
    painter.thread().unpark();
    painter.join().unwrap();
    let ([read, stack, paint], [notes, kept]) = total;
    let ms = |ns: u64| ns as f64 / 1e6;
    let song_s = (end - from) as f64 * grid.px / 1e6;
    println!("{notes} notes in {song_s:.2} s of song, painted in {wall:.3} s: {:.1} M notes/s, {:.2} x real time",
        notes as f64 / wall / 1e6, song_s / wall);
    println!("notes: {notes} read, {kept} may show");
    println!("stage ms: read={:.1} stack={:.1} paint={:.1}", ms(read), ms(stack), ms(paint));
    // Whole tenths of a second of song, slowest first.
    let mut tenths = std::collections::BTreeMap::<u64, (Duration, u64)>::new();
    for (first, took, read) in steps {
        let t = tenths.entry((first as f64 * grid.px / 1e5) as u64).or_default();
        *t = (t.0 + took, t.1 + read);
    }
    let mut slow: Vec<_> = tenths.into_iter().collect();
    slow.sort_by_key(|t| std::cmp::Reverse(t.1.0));
    for (at, (took, read)) in slow.iter().take(5) {
        println!("  at {:.1} s: {:.0} ms for 100 ms of song, {:.1} M notes/s", *at as f64 / 10.0, took.as_secs_f64() * 1e3, *read as f64 / 1e5);
    }
    // Row by row, so that the hash doesn't depend on how the rows were cut into steps.
    let mut hash = std::hash::DefaultHasher::new();
    for rows in &picture {
        for r in 0..rows.count.min((end - rows.first.min(end)) as usize) {
            for key in 0..KEYS { hash.write_u32(rows.texels.get(key * rows.count + r).map_or(0, |&c| u32::from_le_bytes(c))); }
        }
    }
    println!("picture {:016x}", hash.finish());
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::overlapping_song;

    /// Leaving out the notes that never show, in each group and then over all, paints what all notes paint.
    #[test]
    fn cells_keep_every_note_that_shows() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rand = move |m: u64| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed % m };
        let grid = RowGrid::new(1.0, 1000, 1); // 1 ms rows
        let (mut left_out, mut deep) = (0, 0);
        for round in 0..3000 {
            let (rows, longest) = (1 + rand(6) as usize, 1 + rand(12));
            let mut groups: Vec<Cells> = (0..1 + rand(4)).map(|_| Cells::default()).collect();
            let mut all: Vec<NoteSegment> = Vec::new();
            for (g, cells) in groups.iter_mut().enumerate() {
                cells.begin(grid, 10, rows, 128);
                for track in 0..1 + rand(3) as u32 {
                    let mut starts: Vec<u64> = (0..rand(12)).map(|_| 9_600 + rand(rows as u64 * 1000 - 200)).collect();
                    starts.sort();
                    for start_us in starts {
                        let n = NoteSegment { start_us, end_us: start_us + rand(longest * 1000), source: g as u32 * 3 + track, track: 0, channel: 0, pitch: 60 };
                        cells.add(n, grid.rows(&n).unwrap(), std::iter::once(60));
                        all.push(n);
                    }
                }
                deep = deep.max(cells.more.len());
                assert!(cells.early.is_empty());
            }
            let picture = |notes: Vec<(u64, u64, u32)>| {
                let mut key = KeyPainter::default();
                for (first, last, source) in notes { key.add(Span { first, last, color: Color32::from_rgb(source as u8 + 1, 0, 0) }); }
                key.run_to(100);
                let mut cells = vec![[0; 4]; 60];
                key.paint(8, &mut cells);
                cells
            };
            all.sort_by_key(|n| n.start_us); // stable: ties keep track order
            let everything = all.iter().map(|n| { let (f, l) = grid.rows(n).unwrap(); (f, l, n.source) }).collect();
            let mut kept = Vec::new();
            for row in 0..rows {
                let mut cell = Vec::new();
                for g in &groups {
                    let mut chain = vec![g.front[row * 128 + 60]];
                    while chain.last().unwrap().behind != 0 { chain.push(g.more[chain.last().unwrap().behind as usize - 1]); }
                    for c in chain.into_iter().rev().filter(|c| c.start != 0) { add_cell(&mut cell, c); }
                }
                kept.extend(cell.iter().map(|c| (10 + row as u64, 10 + c.last as u64, c.track >> 4)));
            }
            left_out += all.len() - kept.len();
            assert_eq!(picture(kept), picture(everything), "round {round}");
        }
        assert!(left_out > 10_000 && deep > 3, "{left_out} left out, {deep} behind others");
    }

    /// Frames until the view is painted (the painter runs on its own time).
    fn settled(strips: &mut Strips, song: &VisualSong, grid: RowGrid, now: u64, view: usize, ring: usize) -> gpu::Film {
        let last = strips.row;
        for _ in 0..5000 {
            let film = strips.frame(song, grid, now, view, ring);
            let ready = |f: &gpu::Film| f.scale == 1.0 && f.row == grid.row_at(now) && f.rows.last().is_some_and(|r| r.end() >= f.row + view as u64);
            if let Some(film) = film.filter(ready) { return film; }
            std::thread::sleep(Duration::from_millis(1));
            strips.row = last; // (asked again it is still the same frame: what passed the line in it stays)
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

        fn frame(&mut self, song: &VisualSong, now: u64, speed: f32, view: u32) -> (gpu::NoteView, [bool; KEYS], [bool; KEYS], [Color32; KEYS]) {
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
            let (lit, struck, colors) = crate::build_note_instances(song, v, now, end, speed, view, true, crate::Perspective::OFF, &mut self.instances);
            (gpu::NoteView { row_mode: v.row_mode, ..gpu::NoteView::vertical(speed, now, -1.0, 2) }, lit, struck, colors)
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
        let (mut compared, mut again) = (0, 0);
        for (mode, speed, view, tracks, notes, seed) in [(1, 0.5, 300, 3, 250, 5), (2, 0.5, 100, 8, 400, 9), (1, 2.0, 200, 12, 900, 77), (2, 3.0, 64, 16, 1500, 3), (1, 0.05, 256, 4, 300, 21), (1, 4.0, 3000, 6, 700, 13)] {
            let song = overlapping_song(tracks, notes, seed);
            let grid = RowGrid::new(speed, view as u32, mode);
            let (mut strips, mut old) = (Strips::default(), Reference::new(mode));
            let mut now = 0u64;
            let (mut jumped, mut was) = (false, [false; KEYS]);
            while now < 5_000_000 {
                let film = settled(&mut strips, &song, grid, now, view, view * 4 + 300);
                let (picture, lit, struck, colors) = old.frame(&song, now, speed, view as u32);
                let (mut got, mut want) = (cells(&film, view), gpu::grid_cells(&old.instances, picture, 100, view));
                // The one difference meant: drawing the notes ends one that comes in over the far edge there.
                for (i, c) in got.iter_mut().chain(&mut want).enumerate() { if i % view + 3 >= view { c[3] &= !(FAR << 2); } }
                if let Some(i) = (0..got.len()).find(|&i| got[i] != want[i]) {
                    let near = |v: &[[u8; 4]]| v[i.saturating_sub(4)..(i + 5).min(v.len())].to_vec();
                    panic!("mode {mode} speed {speed} now {now}: key {} row {}\n got {:?}\nwant {:?}", i / view, i % view, near(&got), near(&want));
                }
                compared += want.iter().filter(|c| c[3] & NOTE != 0).count();
                let (l, s, c) = strips.lit();
                for key in 0..KEYS { assert_eq!((l[key], c[key]), (lit[key], colors[key]), "mode {mode} speed {speed} now {now} key {key}"); }
                for key in 0..KEYS { assert_eq!(s[key], struck[key], "struck: mode {mode} speed {speed} now {now} key {key}"); }
                again += (0..KEYS).filter(|&key| s[key] && was[key]).count();
                was = l;
                // A stall or a seek ahead in the middle; otherwise uneven frames.
                now += if now > 1_000_000 && !jumped { jumped = true; 1_700_000 } else { 11_000 + now % 29_000 };
            }
        }
        assert!(compared > 100_000, "{compared} cells had notes");
        assert!(again > 1000, "{again} times a lit key was struck again");
    }

    /// The same pixels as the notes drawn as they were, with the ring going round several times, both
    /// ways up and sideways.
    #[test]
    fn a_scrolled_ring_draws_the_same_pixels() {
        let Ok(mut gpu) = gpu::Offscreen::new(96, 96) else { eprintln!("no GPU, skipped"); return };
        let song = overlapping_song(6, 400, 11);
        let (view, speed, ring) = (96usize, 0.4f32, 400usize);
        let grid = RowGrid::new(speed, view as u32, 1);
        let mut keys = [gpu::KeyPosition { left: 0.0, right: 0.0, lit_from: 0.0, lit_to: 0.0 }; 256];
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
