//! Giant tracks, packed in pieces on several threads.
//!
//! One thread (the `Cutter`) walks the track and cuts it between two events every
//! `PIECE_EVENTS`. It notes just what a piece must know of the track before it: the tick, the
//! running status, and how many notes are held on each key. Then any thread can pack any
//! piece (`pack_piece`). Note-offs end the oldest open note of their key, so a piece's
//! first ones, as many as notes were held, belong to notes of earlier pieces: they are only
//! listed. The `Joiner` takes the pieces in order and gives held notes the ends found for them.
//! A piece whose notes have all ended can be written, again by any thread.
//!
//! The pieces' chunk lists, one after another, are the track: the same records as from
//! `pack_track`, the first of each piece with everything spelled out.

use super::*;
use crossbeam_channel::{Receiver, Sender};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};

/// Bytes of a giant track unpacked at a time.
pub(super) const BLOCK: usize = if cfg!(test) { 1 << 10 } else { 1 << 20 };

/// The error when something else went wrong first, which tells why.
pub(super) const STOPPED: &str = "Loading stopped";

/// Events in a piece: about 1 MB. (Bigger ones are no faster, and take more memory on every thread.)
pub(super) const PIECE_EVENTS: u32 = 1 << 18;

const SLOTS: usize = 16 * 256;

/// A count for each channel and key (channel * 256 + key).
type PerKey = Box<[u32; SLOTS]>;

/// The start of a piece, and what it must know of the track before it.
struct Cut {
    at: WalkState,
    /// Tick of the last event before it that has a record.
    last: u64,
    /// Too much waits behind some held notes (see `MAX_PENDING`): so many of the oldest on
    /// these keys end here.
    ended: Vec<(u16, u32)>,
    /// Notes still held.
    held: PerKey,
    /// Events in the piece that become records: each takes as much memory as a `Pending` while
    /// it waits. (SysEx counts more, see `weight`.)
    queued: u64,
}

/// A payload counts as many events as would take its memory while they wait.
fn weight(payload: usize) -> u64 {
    (payload / std::mem::size_of::<Pending>()) as u64
}

/// Finds a track's cuts. Everything waits for it, so it does as little as possible.
struct Cutter {
    piece_events: u32,
    most_waiting: u64,
    at: WalkState,
    last: u64,
    queued: u64,
    /// Note-ons so far, and note-offs that ended one: the difference is held.
    opens: PerKey,
    closes: PerKey,
    /// Some of the earlier cuts that notes may still be held from: `queued` and `opens` there.
    earlier: VecDeque<(u64, PerKey)>,
}

impl Cutter {
    /// Notes end early once more than `most_waiting` events are queued behind them.
    fn new(piece_events: u32, most_waiting: u64) -> Self {
        let none = Box::new([0; SLOTS]);
        Cutter { piece_events, most_waiting, at: WalkState::default(), last: 0, queued: 0, opens: none.clone(), closes: none, earlier: VecDeque::new() }
    }

    /// Walk one piece; true if the track ends with it.
    fn next<R: Read>(&mut self, input: &mut Input<R>) -> Result<(Cut, bool), ParseError> {
        let mut cut = Cut { at: self.at, last: self.last, ended: Vec::new(), held: Box::new([0; SLOTS]), queued: 0 };
        let mut too_old = None;
        while self.earlier.front().is_some_and(|e| self.queued - e.0 > self.most_waiting) {
            too_old = self.earlier.pop_front();
        }
        if let Some((_, opens)) = too_old {
            for (slot, (&then, closes)) in opens.iter().zip(self.closes.iter_mut()).enumerate() {
                if then > *closes {
                    cut.ended.push((slot as u16, then - *closes));
                    *closes = then;
                }
            }
        }
        for (held, (opens, closes)) in cut.held.iter_mut().zip(self.opens.iter().zip(self.closes.iter())) {
            *held = opens - closes;
        }
        // (16 are enough, and a cut's counts take 16 KB)
        if self.earlier.back().is_none_or(|e| self.queued - e.0 >= self.most_waiting / 16) {
            self.earlier.push_back((self.queued, self.opens.clone()));
        }

        let (opens, closes) = (&mut *self.opens, &mut *self.closes);
        let (mut left, mut queued, mut last) = (self.piece_events as i64, 0u64, self.last);
        let over = walk_raw_track(input, &mut self.at, |tick, ev| {
            left -= 1;
            match ev {
                RawEvent::Channel { status, d1, d2 } => {
                    let slot = (status as usize & 0x0F) << 8 | d1 as usize;
                    if status & 0xE0 == 0x80 && (status & 0x10 == 0 || d2 == 0) {
                        // (one with nothing open is ignored, as in `Sequencer`)
                        closes[slot] += (closes[slot] < opens[slot]) as u32;
                    } else {
                        opens[slot] += (status & 0xF0 == 0x90) as u32;
                        queued += 1;
                        last = tick;
                    }
                }
                RawEvent::SysEx(_, payload) => {
                    left -= weight(payload.len()) as i64;
                    queued += 1 + weight(payload.len());
                    last = tick;
                }
                RawEvent::Skipped(len) => left -= weight(len) as i64,
                RawEvent::Tempo(_) => {}
            }
            left > 0
        })?;
        self.queued += queued;
        self.last = last;
        cut.queued = queued;
        Ok((cut, over))
    }
}

/// A piece, packed up to the first note in it that is still open at its end.
struct Piece<'a> {
    out: Packer<'a>,
    /// That note and everything after it, and the payloads of the SysEx among them.
    waiting: VecDeque<Pending>,
    arena: Vec<u8>,
    /// The open notes in `waiting`, in order.
    open: Vec<u32>,
    /// Ends of notes of earlier pieces: at its start (see `Cut::ended`), and its note-offs, as
    /// the low 32 bits of the tick and channel+key | the next 8 bits << 24.
    start: u64,
    ended: Vec<(u16, u32)>,
    foreign: Vec<[u32; 2]>,
    tempos: Vec<(u64, u32)>,
    end_tick: u64,
    note_count: u64,
    pitch_range: Option<(u8, u8)>,
    channels: u16,
}

/// Pack a piece: `input` is its bytes.
fn pack_piece<'a, R: Read>(input: &mut Input<R>, cut: Cut, vel_levels: u8, scratch: &mut Scratch, dedup: &'a Dedup) -> Result<Piece<'a>, ParseError> {
    let Cut { mut at, last, ended, mut held, .. } = cut;
    let start = at.tick;
    let mut out = Packer::new(dedup, vel_levels);
    out.start_after(last);
    let mut seq = Sequencer::new(&mut scratch.queue);
    let (mut foreign, mut tempos) = (Vec::new(), Vec::new());
    walk_raw_track(input, &mut at, |tick, ev| {
        match ev {
            RawEvent::Channel { status, d1, d2 } => {
                let slot = (status as usize & 0x0F) << 8 | d1 as usize;
                if status & 0xE0 == 0x80 && (status & 0x10 == 0 || d2 == 0) && held[slot] > 0 {
                    held[slot] -= 1;
                    foreign.push([tick as u32, slot as u32 | ((tick >> 32) as u32) << 24]);
                } else {
                    seq.event(tick, status, d1, d2, &mut |p, x| out.emit(p, x));
                }
            }
            RawEvent::Tempo(t) => tempos.push((tick, t)),
            RawEvent::SysEx(status, bytes) => seq.sysex(tick, status, bytes, &mut |p, x| out.emit(p, x)),
            RawEvent::Skipped(_) => {}
        }
        true
    })?;
    let open = (0..).zip(&*seq.queue).filter(|(_, p)| p.is_open()).map(|(i, _)| i).collect();
    let waiting = if seq.queue.is_empty() { VecDeque::new() } else { std::mem::take(seq.queue) };
    let (arena, note_count, pitch_range, channels) = (std::mem::take(&mut seq.arena), seq.note_count, seq.pitch_range, seq.channels);
    let mut piece = Piece { out, waiting, arena, open, start, ended, foreign, tempos, end_tick: at.tick, note_count, pitch_range, channels };
    if piece.waiting.is_empty() {
        piece.write();
    }
    Ok(piece)
}

impl Piece<'_> {
    /// Write what waited, now that its notes have their ends (or never get one).
    fn write(&mut self) {
        for p in std::mem::take(&mut self.waiting) {
            self.out.emit(&p, &self.arena);
        }
        self.arena = Vec::new();
        self.out.flush();
    }
}

/// Puts a track's pieces together. It only looks at the notes held across cuts, so one
/// thread at a time is enough.
struct Joiner<'a> {
    /// The notes held, per channel and key, oldest first: the piece's number and the note's
    /// place in its `waiting`.
    held: Vec<VecDeque<(u32, u32)>>,
    /// The pieces they are in, and how many each still has.
    pieces: HashMap<u32, (Piece<'a>, usize)>,
    added: u32,
    /// Chunk lists of the pieces written.
    lists: Vec<Vec<u32>>,
    track: PackedTrack,
}

impl<'a> Joiner<'a> {
    fn new() -> Self {
        Joiner { held: vec![VecDeque::new(); SLOTS], pieces: HashMap::new(), added: 0, lists: Vec::new(), track: PackedTrack::default() }
    }

    /// Take the next piece. Pieces that can be written now go to `ready`, with their numbers.
    fn add(&mut self, mut piece: Piece<'a>, ready: &mut Vec<(u32, Piece<'a>)>) {
        for (slot, n) in std::mem::take(&mut piece.ended) {
            for _ in 0..n {
                self.end(slot as usize, piece.start, ready);
            }
        }
        for [low, w] in std::mem::take(&mut piece.foreign) {
            self.end(w as usize & (SLOTS - 1), low as u64 | (w as u64 >> 24) << 32, ready);
        }
        let t = &mut self.track;
        for (tick, us) in std::mem::take(&mut piece.tempos) {
            t.tempos.push(tick, us);
        }
        t.end_tick = piece.end_tick;
        t.note_count += piece.note_count;
        t.channels |= piece.channels;
        t.pitch_range = match (t.pitch_range, piece.pitch_range) {
            (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
            (a, b) => a.or(b),
        };
        let no = self.added;
        self.added += 1;
        for i in std::mem::take(&mut piece.open) {
            self.held[piece.waiting[i as usize].slot()].push_back((no, i));
        }
        match piece.waiting.iter().filter(|p| p.is_open()).count() {
            0 => ready.push((no, piece)),
            n => { self.pieces.insert(no, (piece, n)); }
        }
    }

    /// The oldest note held on a key ends at `tick`.
    fn end(&mut self, slot: usize, tick: u64, ready: &mut Vec<(u32, Piece<'a>)>) {
        let Some((no, i)) = self.held[slot].pop_front() else { return debug_assert!(false, "no such note") };
        let (piece, left) = self.pieces.get_mut(&no).expect("a piece with open notes");
        piece.waiting[i as usize].close(tick);
        *left -= 1;
        if *left == 0 {
            let (piece, _) = self.pieces.remove(&no).unwrap();
            ready.push((no, piece));
        }
    }

    /// The track is over: the notes still held are never released.
    fn finish(&mut self, ready: &mut Vec<(u32, Piece<'a>)>) {
        ready.extend(self.pieces.drain().map(|(no, (piece, _))| (no, piece)));
    }

    /// A piece from `add` or `finish` is written.
    fn written(&mut self, no: u32, piece: Piece<'a>) {
        let no = no as usize;
        if self.lists.len() <= no {
            self.lists.resize(no + 1, Vec::new());
        }
        self.lists[no] = piece.out.refs;
        self.track.stats.add(&piece.out.stats);
        self.track.logical_bytes += piece.out.logical_bytes;
    }

    fn into_track(self) -> PackedTrack {
        PackedTrack { refs: self.lists.concat(), ..self.track }
    }

    #[cfg(test)]
    fn waiting(&self) -> usize {
        self.pieces.values().map(|(p, _)| p.waiting.len()).sum()
    }
}

// ------------------------------------------------------------------
// The threads
// ------------------------------------------------------------------

/// Where a piece's bytes are.
pub(super) enum Bytes {
    /// In the crew's file.
    OnDisk { at: u64, len: usize },
    /// In these blocks, from `start` in the first one on.
    Held { blocks: Vec<Arc<Block>>, start: usize, len: usize },
}

/// What a giant track is read from to find its cuts. A piece's bytes are needed once more, by
/// the thread that packs it.
pub(super) trait Reread: Read {
    /// Where the next `len` bytes are, going on from the last call.
    fn piece(&mut self, len: usize) -> Bytes;
}

/// A track of a file: its pieces are read from there again (only that counts as progress).
pub(super) struct OnDisk<'a> {
    file: FileAt<'a>,
    next: u64,
}

impl<'a> OnDisk<'a> {
    pub(super) fn new(file: &'a File, offset: u64, unseen: &'a Progress) -> Self {
        OnDisk { file: FileAt { file, offset, progress: unseen }, next: offset }
    }
}

impl Read for OnDisk<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}

impl Reread for OnDisk<'_> {
    fn piece(&mut self, len: usize) -> Bytes {
        let at = self.next;
        self.next += len as u64;
        Bytes::OnDisk { at, len }
    }
}

/// Part of a track, handed back to be filled again once nobody needs it (if few others are).
pub(super) struct Block {
    bytes: Vec<u8>,
    free: Sender<Vec<u8>>,
}

impl Drop for Block {
    fn drop(&mut self) {
        let _ = self.free.try_send(std::mem::take(&mut self.bytes));
    }
}

/// A track that comes in blocks from another thread: they are kept until its pieces are packed.
pub(super) struct Blocks<'a> {
    from: Receiver<std::io::Result<Vec<u8>>>,
    free: Sender<Vec<u8>>,
    /// What waits in `from` counts here.
    ahead: Option<&'a ByteBudget>,
    kept: VecDeque<Arc<Block>>,
    /// Where the next piece starts in the first block, and what is read of the last one.
    start: usize,
    pos: usize,
}

impl<'a> Blocks<'a> {
    pub(super) fn new(from: Receiver<std::io::Result<Vec<u8>>>, free: Sender<Vec<u8>>, ahead: Option<&'a ByteBudget>) -> Self {
        Blocks { from, free, ahead, kept: VecDeque::new(), start: 0, pos: 0 }
    }
}

impl Read for Blocks<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(b) = self.kept.back().filter(|b| self.pos < b.bytes.len()) {
                let n = buf.len().min(b.bytes.len() - self.pos);
                buf[..n].copy_from_slice(&b.bytes[self.pos..][..n]);
                self.pos += n;
                return Ok(n);
            }
            let Ok(bytes) = self.from.recv() else { return Ok(0) };
            let bytes = bytes?;
            if let Some(ahead) = self.ahead {
                ahead.release(bytes.len() as u64);
            }
            self.kept.push_back(Arc::new(Block { bytes, free: self.free.clone() }));
            self.pos = 0;
        }
    }
}

impl Reread for Blocks<'_> {
    fn piece(&mut self, len: usize) -> Bytes {
        let (start, end) = (self.start, self.start + len);
        let (mut blocks, mut covered) = (Vec::new(), 0);
        for b in &self.kept {
            if covered >= end {
                break;
            }
            covered += b.bytes.len();
            blocks.push(b.clone());
        }
        self.start = end;
        while self.kept.front().is_some_and(|b| b.bytes.len() <= self.start) && self.kept.len() > 1 {
            self.start -= self.kept.pop_front().unwrap().bytes.len();
        }
        Bytes::Held { blocks, start, len }
    }
}

/// Reads held blocks one after another.
struct Held<'a> {
    blocks: &'a [Arc<Block>],
    pos: usize,
}

impl Read for Held<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while let Some((b, rest)) = self.blocks.split_first() {
            if self.pos < b.bytes.len() {
                let n = buf.len().min(b.bytes.len() - self.pos);
                buf[..n].copy_from_slice(&b.bytes[self.pos..][..n]);
                self.pos += n;
                return Ok(n);
            }
            (self.blocks, self.pos) = (rest, self.pos - b.bytes.len());
        }
        Ok(0)
    }
}

/// A giant track being packed: what its pieces have in common.
struct Joining<'a> {
    state: Mutex<State<'a>>,
    /// All of its jobs are done.
    done: Condvar,
    /// `State::error` is set.
    failed: AtomicBool,
}

struct State<'a> {
    joiner: Joiner<'a>,
    /// Packed pieces that wait for one before them, and what they take of the budget.
    early: HashMap<u32, (Piece<'a>, u64)>,
    /// How many pieces the track has, once known.
    pieces: Option<u32>,
    /// Jobs not done yet.
    jobs: usize,
    /// Its share of `Progress::live_notes` and `live_bytes`.
    live: u64,
    bytes: u64,
    error: Option<ParseError>,
}

enum Work<'a> {
    /// Pack a piece, which takes so much of the budget.
    Pack(Cut, Bytes, u64),
    /// Write what waited in a piece.
    Write(Piece<'a>),
}

struct Job<'a> {
    track: Arc<Joining<'a>>,
    no: u32,
    work: Work<'a>,
}

/// Packs the pieces of giant tracks. Threads that call `work` do that until `close`.
///
/// They never wait for anything but work, so the piece that others wait for always gets done.
/// Only the cutters wait, for `budget`: a piece counts there until its track's `Joiner` has it.
/// (No longer: a piece kept there for a note that is still held would block it for good. What
/// waits there is bounded by `MAX_PENDING` for each track.)
pub(super) struct Crew<'a> {
    /// What to do next, and whether it is over.
    jobs: Mutex<(VecDeque<Job<'a>>, bool)>,
    more: Condvar,
    budget: &'a ByteBudget,
    dedup: &'a Dedup,
    vel_levels: u8,
    piece_events: u32,
    /// Where `Bytes::OnDisk` are.
    path: Option<&'a Path>,
    progress: &'a Progress,
}

impl<'a> Crew<'a> {
    pub(super) fn new(budget: &'a ByteBudget, dedup: &'a Dedup, vel_levels: u8, piece_events: u32, path: Option<&'a Path>, progress: &'a Progress) -> Self {
        Crew { jobs: Default::default(), more: Condvar::new(), budget, dedup, vel_levels, piece_events, path, progress }
    }

    /// Run `f` while `threads` threads pack the pieces of the tracks it hands to `pack`.
    pub(super) fn with<T>(&self, threads: usize, f: impl FnOnce() -> T) -> T {
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| self.work());
            }
            let out = f();
            self.jobs.lock().unwrap().1 = true;
            self.more.notify_all();
            out
        })
    }

    /// Pack a track: this thread finds its cuts.
    pub(super) fn pack<S: Reread>(&self, input: &mut Input<S>) -> Result<PackedTrack, ParseError> {
        let state = State { joiner: Joiner::new(), early: HashMap::new(), pieces: None, jobs: 0, live: 0, bytes: 0, error: None };
        let track = Arc::new(Joining { state: Mutex::new(state), done: Condvar::new(), failed: AtomicBool::new(false) });
        let cut = self.cut(&track, input);
        let mut state = track.state.lock().unwrap();
        match cut {
            Ok(pieces) => state.pieces = Some(pieces),
            Err(e) => self.fail(&track, &mut state, e),
        }
        self.join(&track, &mut state); // (they may all be packed already)
        while state.jobs > 0 {
            state = track.done.wait(state).unwrap();
        }
        self.progress.live_notes.fetch_sub(state.live, Relaxed);
        self.progress.live_bytes.fetch_sub(state.bytes, Relaxed);
        match state.error.take() {
            Some(e) => Err(e),
            None => Ok(std::mem::replace(&mut state.joiner, Joiner::new()).into_track()),
        }
    }

    /// Cut the track and hand out its pieces; how many there are.
    fn cut<S: Reread>(&self, track: &Arc<Joining<'a>>, input: &mut Input<S>) -> Result<u32, ParseError> {
        let mut cutter = Cutter::new(self.piece_events, MAX_PENDING as u64);
        for no in 0.. {
            let before = input.remaining();
            let (cut, over) = cutter.next(input)?;
            let len = before - input.remaining();
            let bytes = input.src.piece(len);
            // Its bytes first, then its events, for as long as they wait.
            let takes = (len as u64).max(cut.queued * std::mem::size_of::<Pending>() as u64);
            if !self.budget.acquire(takes) || track.failed.load(Relaxed) {
                self.budget.release(takes);
                return Err(STOPPED.into());
            }
            self.progress.live_bytes.fetch_add(len as u64, Relaxed);
            {
                let mut state = track.state.lock().unwrap();
                state.jobs += 1;
                state.bytes += len as u64;
            }
            self.jobs.lock().unwrap().0.push_back(Job { track: track.clone(), no, work: Work::Pack(cut, bytes, takes) });
            self.more.notify_one();
            if over {
                return Ok(no + 1);
            }
        }
        unreachable!("a track has fewer than 2^32 bytes")
    }

    /// Join the pieces that are next in order; what can be written now is, before anything else.
    fn join(&self, track: &Arc<Joining<'a>>, state: &mut State<'a>) {
        let (mut ready, mut joined, before) = (Vec::new(), 0, state.live);
        while let Some((piece, takes)) = state.early.remove(&state.joiner.added) {
            state.live += piece.note_count;
            state.joiner.add(piece, &mut ready);
            joined += takes;
        }
        self.progress.live_notes.fetch_add(state.live - before, Relaxed);
        if state.pieces == Some(state.joiner.added) {
            state.joiner.finish(&mut ready);
        }
        self.budget.release(joined);
        for (no, piece) in ready {
            if piece.waiting.is_empty() {
                state.joiner.written(no, piece);
                continue;
            }
            state.jobs += 1;
            self.jobs.lock().unwrap().0.push_front(Job { track: track.clone(), no, work: Work::Write(piece) });
            self.more.notify_one();
        }
    }

    /// Give up on a track; the first reason counts. Its cutter may be waiting for what the
    /// packed pieces take of the budget.
    fn fail(&self, track: &Joining<'a>, state: &mut State<'a>, e: ParseError) {
        state.error.get_or_insert(e);
        track.failed.store(true, Relaxed);
        self.budget.release(state.early.drain().map(|(_, (_, takes))| takes).sum());
    }

    /// Pack pieces until there are no more tracks.
    fn work(&self) {
        let (mut window, mut scratch, mut file) = (Vec::new(), Scratch::default(), None);
        loop {
            let job = {
                let mut jobs = self.jobs.lock().unwrap();
                loop {
                    if let Some(job) = jobs.0.pop_front() {
                        break job;
                    }
                    if jobs.1 {
                        return;
                    }
                    jobs = self.more.wait(jobs).unwrap();
                }
            };
            let Job { track, no, work } = job;
            match work {
                Work::Pack(cut, bytes, takes) => {
                    let piece = if track.failed.load(Relaxed) {
                        Err(STOPPED.into())
                    } else {
                        window.resize(WINDOW, 0);
                        self.pack_piece(cut, bytes, &mut window, &mut scratch, &mut file)
                    };
                    scratch.trim();
                    let mut state = track.state.lock().unwrap();
                    let failed = state.error.is_some();
                    match piece {
                        Ok(piece) if !failed => {
                            state.early.insert(no, (piece, takes));
                            self.join(&track, &mut state);
                        }
                        Ok(_) => self.budget.release(takes),
                        Err(e) => {
                            self.budget.release(takes);
                            self.fail(&track, &mut state, e);
                        }
                    }
                    track.job_done(&mut state);
                }
                Work::Write(mut piece) => {
                    piece.write();
                    let mut state = track.state.lock().unwrap();
                    state.joiner.written(no, piece);
                    track.job_done(&mut state);
                }
            }
        }
    }

    fn pack_piece(&self, cut: Cut, bytes: Bytes, window: &mut [u8], scratch: &mut Scratch, file: &mut Option<File>) -> Result<Piece<'a>, ParseError> {
        match bytes {
            Bytes::OnDisk { at, len } => {
                let file = match file {
                    Some(f) => f,
                    None => file.insert(File::open(self.path.expect("a file"))?),
                };
                let src = FileAt { file, offset: at, progress: self.progress };
                pack_piece(&mut Input::streaming(window, src, len), cut, self.vel_levels, scratch, self.dedup)
            }
            Bytes::Held { blocks, start, len } => {
                let src = Held { blocks: &blocks, pos: start };
                pack_piece(&mut Input::streaming(window, src, len), cut, self.vel_levels, scratch, self.dedup)
            }
        }
    }
}

impl Joining<'_> {
    fn job_done(&self, state: &mut State) {
        state.jobs -= 1;
        if state.jobs == 0 {
            self.done.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{decode, random_track, Rng};
    use super::*;

    /// A track packed in pieces on one thread, and the most events that ever waited in the joiner.
    fn in_pieces(raw: &[u8], piece_events: u32, window: usize, most_waiting: u64, levels: u8, dedup: &Dedup) -> Result<(PackedTrack, usize, u32), ParseError> {
        let mut buf = vec![0; window];
        let mut input = Input::streaming(&mut buf, raw, raw.len());
        let (mut cutter, mut joiner) = (Cutter::new(piece_events, most_waiting), Joiner::new());
        let (mut scratch, mut ready, mut most, mut pieces) = (Scratch::default(), vec![], 0, 0);
        loop {
            let start = raw.len() - input.remaining();
            let (cut, over) = cutter.next(&mut input)?;
            let bytes = &raw[start..raw.len() - input.remaining()];
            let piece = pack_piece(&mut Input::streaming(&mut vec![0; window], bytes, bytes.len()), cut, levels, &mut scratch, dedup)?;
            joiner.add(piece, &mut ready);
            pieces += 1;
            most = most.max(joiner.waiting());
            if over {
                joiner.finish(&mut ready);
            }
            // In any order: here the last first.
            while let Some((no, mut piece)) = ready.pop() {
                piece.write();
                joiner.written(no, piece);
            }
            if over {
                return Ok((joiner.into_track(), most, pieces));
            }
        }
    }

    fn whole(raw: &[u8], levels: u8, dedup: &Dedup) -> Result<PackedTrack, ParseError> {
        pack_track(&mut Input::whole(&mut raw.to_vec()), levels, &mut Scratch::default(), dedup, None)
    }

    /// Everything a track's listener could tell it by.
    fn facts(t: PackedTrack, dedup: Dedup) -> (Vec<(u64, Record)>, Vec<(u64, u32)>, u64, u64, Option<(u8, u8)>, u16, u64) {
        let other = (t.pitch_range, t.channels, t.stats.notes);
        let m = MidiFile::assemble(96, [vec![t]], dedup, 0, Default::default());
        (decode(&m, 0), m.tempos.iter().collect(), m.end_tick, m.note_count, other.0, other.1, other.2)
    }

    fn check(raw: &[u8], piece_events: u32, window: usize, levels: u8, what: &str) {
        let (one, many) = (Dedup::new(), Dedup::new());
        let want = whole(raw, levels, &one).unwrap();
        let (got, ..) = in_pieces(raw, piece_events, window, u64::MAX, levels, &many).unwrap();
        assert_eq!(facts(got, many), facts(want, one), "{what}, pieces of {piece_events}, window {window}");
    }

    #[test]
    fn a_track_in_pieces_is_the_track_in_one() {
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        for seed in 0..300 {
            let events = if seed % 50 == 0 { 5000 } else { 1 + rng.below(200) as usize };
            let (raw, want) = random_track(&mut rng, events);
            for piece in [1, 2, 3, 7, 50, 1000] {
                // (a piece per event of a long track is slow to test and tells nothing new)
                if events > 1000 && piece < 7 { continue }
                for window in [16, 1 << 20] {
                    check(&raw, piece, window, 127, &format!("seed {seed}"));
                }
            }
            check(&raw, 3, 64, 1, &format!("seed {seed}, one velocity"));
            let dedup = Dedup::new();
            let (t, ..) = in_pieces(&raw, 5, 64, u64::MAX, 127, &dedup).unwrap();
            assert_eq!(facts(t, dedup).0, want.records, "seed {seed}");
        }
        // Keys above 127, as in 256-key files.
        let mut raw = vec![];
        for i in 0..400u32 {
            raw.extend([(i % 3) as u8, 0x90 | (i % 2) as u8, 120 + (i % 16) as u8, if i % 5 < 3 { 90 } else { 0 }]);
        }
        for piece in [1, 2, 7, 50] {
            check(&raw, piece, 1 << 20, 127, "256 keys");
        }
    }

    #[test]
    fn notes_held_over_many_pieces_keep_their_lengths() {
        // Pieces of 10 events. Four notes on key 60, one in each of the first four pieces, and
        // others in between; released from the eleventh piece on, one a piece, but for the last.
        let (mut raw, mut want) = (vec![], vec![]);
        let mut tick = 0u64;
        for piece in 0..20u64 {
            for i in 0..10u64 {
                tick += 1;
                raw.push(1);
                match i {
                    0 if piece < 4 => {
                        raw.extend([0x93, 60, 10 + piece as u8]);
                        let dur = if piece < 3 { Some(((10 + piece) * 10 + 6 - piece * 10 - 1) as u32) } else { None };
                        want.push((tick, Record::Note { ch: 3, key: 60, vel: 10 + piece as u8, dur }));
                    }
                    5 if (10..13).contains(&piece) => raw.extend([0x83, 60, 0]),
                    // Right at a cut, on both sides of it.
                    9 if piece == 5 => {
                        raw.extend([0xF0, 3, 0x55, 0x55, 0x55]);
                        want.push((tick, Record::Sysex { status: 0xF0, at: 0, len: 3 }));
                    }
                    0 if piece == 6 => raw.extend([0xFF, 0x51, 3, 1, 2, 3]),
                    _ => {
                        raw.extend([0xB3, 7, i as u8]);
                        want.push((tick, Record::Other { status: 0xB3, d1: 7, d2: i as u8 }));
                    }
                }
            }
        }
        let dedup = Dedup::new();
        let (t, _, pieces) = in_pieces(&raw, 10, 1 << 20, u64::MAX, 127, &dedup).unwrap();
        assert!((20..=21).contains(&pieces), "{pieces}");
        let (records, tempos, end, notes, ..) = facts(t, dedup);
        assert_eq!((records, tempos, end, notes), (want, vec![(61, 0x01_02_03)], 200, 4));
    }

    #[test]
    fn a_damaged_track_fails_the_same_in_pieces() {
        let mut rng = Rng(0xDEAD_BEEF_0BAD_F00D);
        let (raw, _) = random_track(&mut rng, 200);
        let mut broken = raw.clone();
        broken.extend([0, 0xF5, 1, 2]);
        for raw in (0..raw.len()).map(|n| &raw[..n]).chain([&broken[..]]) {
            for piece in [1, 7, 50] {
                let (one, many) = (Dedup::new(), Dedup::new());
                match (whole(raw, 127, &one), in_pieces(raw, piece, 64, u64::MAX, 127, &many)) {
                    (Ok(want), Ok((got, ..))) => assert_eq!(facts(got, many), facts(want, one), "{} bytes", raw.len()),
                    (want, got) => assert_eq!(got.err().map(|e| e.0), want.err().map(|e| e.0), "{} bytes", raw.len()),
                }
            }
        }
    }

    #[test]
    fn what_waits_behind_a_stuck_note_stays_bounded() {
        // A note that is never released, and one like it in every tenth place, among 5,000 others.
        let mut raw = vec![0, 0x90, 60, 100];
        for i in 0..5000u32 {
            raw.extend([1, 0x90, 61 + (i % 3) as u8, 90, 0, 61 + (i % 3) as u8, 0]);
            if i % 10 == 9 {
                raw.extend([0, 0x90, 30, 100]);
            }
        }
        // A last one on the first one's key, which is released.
        raw.extend([0, 0x90, 60, 80, 9, 60, 0]);
        let dedup = Dedup::new();
        let (t, most, _) = in_pieces(&raw, 10, 1 << 20, 100, 127, &dedup).unwrap();
        assert!((20..=120).contains(&most), "{most}"); // (1,800 without the limit)
        let records = facts(t, dedup).0;
        let keys = |k| records.iter().filter_map(move |r| match r.1 { Record::Note { key, vel, dur, .. } if key == k => Some((vel, dur)), _ => None });
        let first: Vec<_> = keys(60).collect();
        assert_eq!((first.len(), first[1]), (2, (80, Some(9))));
        assert!((80..=120).contains(&first[0].1.unwrap()), "{first:?}");
        // All but the last few of the others end early, too.
        let stuck: Vec<_> = keys(30).map(|(_, dur)| dur).collect();
        assert_eq!(stuck.len(), 500);
        assert!(stuck[..480].iter().all(|d| (80..=120).contains(&d.unwrap())), "{stuck:?}");
        assert_eq!(*stuck.last().unwrap(), None);
        assert!((61..64).all(|k| keys(k).all(|n| n == (90, Some(0)))));
    }

    #[test]
    fn long_payloads_make_short_pieces() {
        let mut raw = vec![];
        for _ in 0..100 {
            raw.extend([1, 0xF0, 0x8C, 0x40]);
            raw.extend([0x55; 1600]);
        }
        let dedup = Dedup::new();
        let (_, _, pieces) = in_pieces(&raw, 1000, 1 << 20, u64::MAX, 127, &dedup).unwrap();
        assert!((10..=12).contains(&pieces), "{pieces}");
        check(&raw, 1000, 1 << 20, 127, "long payloads");
    }

    /// Where a piece starts in a passage that repeats is chance. Its chunks must soon be the
    /// same as in the other pieces all the same.
    #[test]
    fn pieces_of_a_repeating_passage_share_their_chunks() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        let (mut one, mut many, mut pieces) = (0, 0, 0);
        for _ in 0..40 {
            let bar: Vec<u8> = (0..5 + rng.below(40)).flat_map(|_| {
                let (key, len) = (rng.below(100) as u8, 1 + rng.below(3) as u8);
                [rng.below(2) as u8, 0x90, key, 100, len, 0x90, key, 0]
            }).collect();
            let raw = bar.repeat(400_000 / bar.len());
            let stored = |d: &Dedup| d.shards.iter().map(|s| s.lock().unwrap().bytes.len()).sum::<usize>();
            let (a, b) = (Dedup::new(), Dedup::new());
            whole(&raw, 127, &a).unwrap();
            pieces += in_pieces(&raw, 5000, 1 << 20, u64::MAX, 127, &b).unwrap().2 as usize;
            (one, many) = (one + stored(&a), many + stored(&b));
        }
        let more = (many - one) / pieces;
        assert!(one < 120_000 && more < 800, "{one} bytes whole, {more} more for each piece"); // (484,377 and 1,308 with a fixed length)
    }

    #[test]
    fn the_same_track_is_cut_the_same() {
        let (raw, _) = random_track(&mut Rng(0xC0FF_EE00_1234_5678), 5000);
        let dedup = Dedup::new();
        let lists = [64, 1 << 20].map(|window| in_pieces(&raw, 100, window, u64::MAX, 127, &dedup).unwrap().0.refs);
        assert_eq!(lists[0], lists[1]);
    }

    /// Fails instead of hanging.
    fn within<T: Send + 'static>(seconds: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || tx.send(f()));
        rx.recv_timeout(std::time::Duration::from_secs(seconds)).expect("it panicked or hangs")
    }

    struct TempFile(std::path::PathBuf);

    impl TempFile {
        fn new(name: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!("fmp_cut_test_{name}_{}", std::process::id()));
            std::fs::write(&path, bytes).unwrap();
            TempFile(path)
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A track that comes in blocks of `size` bytes, and then `end` if it breaks off.
    fn blocks(raw: &[u8], size: usize, end: Option<IoError>) -> Blocks<'static> {
        let (tx, rx) = crossbeam_channel::unbounded();
        for b in raw.chunks(size) {
            tx.send(Ok(b.to_vec())).unwrap();
        }
        if let Some(e) = end {
            tx.send(Err(e)).unwrap();
        }
        Blocks::new(rx, crossbeam_channel::unbounded().0, None)
    }

    #[test]
    fn pieces_packed_by_a_crew_give_the_same_tracks() {
        within(20, || {
            let mut rng = Rng(0x0F0F_1E1E_2D2D_3C3C);
            // Each starts with a note that is held to the end.
            let mut raws: Vec<Vec<u8>> = (0..40).map(|_| {
                let events = 1 + rng.below(3000) as usize;
                [&[0, 0x9F, 100, 77][..], &random_track(&mut rng, events).0, &[1, 0x8F, 100, 0]].concat()
            }).collect();
            raws[21] = raws[20].clone();
            let file = TempFile::new("crew", &raws.concat());
            for budget in [1, 100_000] {
                let (dedup, progress, unseen, budget) = (Dedup::new(), Progress::default(), Progress::default(), ByteBudget::new(budget));
                let crew = Crew::new(&budget, &dedup, 127, 20, Some(&file.0), &progress);
                let next = std::sync::atomic::AtomicUsize::new(0);
                let tracks = Mutex::new(Vec::new());
                crew.with(3, || std::thread::scope(|s| {
                    for _ in 0..4 {
                        s.spawn(|| {
                            let f = File::open(&file.0).unwrap();
                            loop {
                                let i = next.fetch_add(1, Relaxed);
                                let Some(raw) = raws.get(i) else { return };
                                let mut window = vec![0; 100];
                                let t = if i % 3 == 0 {
                                    let at = raws[..i].iter().map(|r| r.len() as u64).sum();
                                    crew.pack(&mut Input::streaming(&mut window, OnDisk::new(&f, at, &unseen), raw.len()))
                                } else {
                                    crew.pack(&mut Input::streaming(&mut window, blocks(raw, 1 + i * 7, None), raw.len()))
                                };
                                tracks.lock().unwrap().push((i, t.unwrap()));
                            }
                        });
                    }
                }));
                let mut tracks = tracks.into_inner().unwrap();
                tracks.sort_by_key(|t| t.0);
                let notes = tracks.iter().map(|t| t.1.note_count).sum::<u64>();
                let m = MidiFile::assemble(96, tracks.into_iter().map(|(_, t)| vec![t]), dedup, 0, Default::default());
                for (i, raw) in raws.iter().enumerate() {
                    let one = Dedup::new();
                    let want = MidiFile::assemble(96, [vec![whole(raw, 127, &one).unwrap()]], one, 0, Default::default());
                    assert_eq!(decode(&m, i), decode(&want, 0), "track {i}");
                }
                assert!(Arc::ptr_eq(&m.tracks[20], &m.tracks[21]));
                assert_eq!((m.note_count, budget.used.lock().unwrap().0, progress.live_notes.load(Relaxed)), (notes, 0, 0));
                // What was read of the file counts, but not the cutters' reading.
                assert_eq!(progress.bytes.load(Relaxed), raws.iter().step_by(3).map(|r| r.len() as u64).sum::<u64>());
            }
        });
    }

    #[test]
    fn a_failed_track_leaves_the_crew_working() {
        within(20, || {
            let mut rng = Rng(0x7777_1111_5555_3333);
            let raw = random_track(&mut rng, 3000).0;
            // What the threads read of the file ends early, unlike what the cutter reads.
            let (file, short) = (TempFile::new("fail", &raw), TempFile::new("short", &raw[..raw.len() / 2]));
            // Room for one piece, for a few, for all.
            for room in [1, 5_000, 1 << 30] {
                let (dedup, progress, unseen, budget) = (Dedup::new(), Progress::default(), Progress::default(), ByteBudget::new(room));
                let crew = Crew::new(&budget, &dedup, 127, 20, Some(&short.0), &progress);
                crew.with(3, || for _ in 0..20 {
                    let mut window = vec![0; 100];
                    let e = crew.pack(&mut Input::streaming(&mut window, blocks(&raw[..raw.len() / 2], 100, Some(IoError::other("it broke"))), raw.len())).err().unwrap();
                    assert_eq!(e.0, "it broke");
                    let e = crew.pack(&mut Input::streaming(&mut window, OnDisk::new(&File::open(&file.0).unwrap(), 0, &unseen), raw.len())).err().unwrap();
                    assert_eq!(e.0, "failed to fill whole buffer");
                    assert_eq!((budget.used.lock().unwrap().0, progress.live_notes.load(Relaxed)), (0, 0));
                    let t = crew.pack(&mut Input::streaming(&mut window, blocks(&raw, 100, None), raw.len())).unwrap();
                    assert_eq!(t.note_count, whole(&raw, 127, &dedup).unwrap().note_count);
                });
            }
        });
    }

    #[test]
    fn bytes_of_a_track_under_way_are_counted() {
        within(20, || {
            let raw = random_track(&mut Rng(0x6006_1331_6006_1331), 3000).0;
            let (tx, rx) = crossbeam_channel::unbounded();
            let send = |part: &[u8]| part.chunks(100).for_each(|b| tx.send(Ok(b.to_vec())).unwrap());
            let (dedup, progress, budget) = (Dedup::new(), Progress::default(), ByteBudget::new(1 << 20));
            let crew = Crew::new(&budget, &dedup, 127, 20, None, &progress);
            let live = || progress.live_bytes.load(Relaxed) as usize;
            let half = raw.len() / 2;
            send(&raw[..half]);
            std::thread::scope(|s| {
                let pack = s.spawn(|| crew.with(3, || crew.pack(&mut Input::streaming(&mut vec![0; 100], Blocks::new(rx, crossbeam_channel::unbounded().0, None), raw.len()))));
                // All of what it can have so far, but for a piece and a window.
                while live() < half - 1000 {
                    std::thread::yield_now();
                }
                assert!(live() <= half);
                send(&raw[half..]);
                pack.join().unwrap().unwrap();
            });
            assert_eq!((live(), progress.live_notes.load(Relaxed)), (0, 0));
        });
    }

    /// The pieces after a bad one are packed long before it fails, and hold all of the budget,
    /// which the cutter waits for.
    #[test]
    fn a_bad_piece_does_not_stop_the_others_for_good() {
        /// Has something long and broken for its tenth piece.
        struct OneBad(Blocks<'static>, u32, Arc<Block>);
        impl Read for OneBad {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl Reread for OneBad {
            fn piece(&mut self, len: usize) -> Bytes {
                self.1 += 1;
                let good = self.0.piece(len);
                if self.1 != 10 {
                    return good;
                }
                Bytes::Held { blocks: vec![self.2.clone()], start: 0, len: self.2.bytes.len() + 1 }
            }
        }
        within(20, || {
            let raw = random_track(&mut Rng(0x5A5A_A5A5_0101_1010), 3000).0;
            let long = Arc::new(Block { bytes: [0, 0xB0, 7, 7].repeat(2 << 20), free: crossbeam_channel::unbounded().0 });
            let (dedup, progress, budget) = (Dedup::new(), Progress::default(), ByteBudget::new(5_000));
            let crew = Crew::new(&budget, &dedup, 127, 20, None, &progress);
            crew.with(3, || {
                let mut window = vec![0; 100];
                let bad = OneBad(blocks(&raw, 100, None), 0, long);
                let e = crew.pack(&mut Input::streaming(&mut window, bad, raw.len())).err().unwrap();
                assert_eq!((e.0.as_str(), budget.used.lock().unwrap().0), ("failed to fill whole buffer", 0));
                assert!(crew.pack(&mut Input::streaming(&mut window, blocks(&raw, 100, None), raw.len())).is_ok());
            });
        });
    }

    #[test]
    fn cancelling_ends_a_cut_track() {
        /// Takes its time.
        struct Slow<'a>(OnDisk<'a>);
        impl Read for Slow<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(std::time::Duration::from_millis(2));
                self.0.read(buf)
            }
        }
        impl Reread for Slow<'_> {
            fn piece(&mut self, len: usize) -> Bytes {
                self.0.piece(len)
            }
        }
        within(20, || {
            // (read 100 bytes at a time, it would take a minute)
            let raw = random_track(&mut Rng(0x4242_4242_2424_2424), 5000).0.repeat(100);
            let file = TempFile::new("cancel", &raw);
            let (dedup, progress, unseen, budget) = (Dedup::new(), Progress::default(), Progress::default(), ByteBudget::new(10_000));
            let crew = Crew::new(&budget, &dedup, 127, 20, Some(&file.0), &progress);
            let (e, late) = std::thread::scope(|s| {
                let pack = s.spawn(|| crew.with(3, || {
                    let f = File::open(&file.0).unwrap();
                    let e = crew.pack(&mut Input::streaming(&mut vec![0; 100], Slow(OnDisk::new(&f, 0, &unseen)), raw.len())).err().unwrap();
                    (e, std::time::Instant::now())
                }));
                std::thread::sleep(std::time::Duration::from_millis(200));
                let at = std::time::Instant::now();
                progress.cancel();
                let (e, done) = pack.join().unwrap();
                (e, done - at)
            });
            assert_eq!(e.0, "Load cancelled");
            assert!(late.as_millis() < 500, "{late:?}");
        });
    }
}
