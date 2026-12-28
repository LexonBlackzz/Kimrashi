//! Tracks packed by as many threads as there are.
//!
//! A track of more than `Sizes::whole` bytes is cut into pieces, and any thread packs any piece.
//! What it must know of the track before it (the tick, the running status, how many notes are held on
//! each key) comes from a quick look at all earlier pieces, which their threads take first:
//!
//! 1. Guess where the piece begins and ends (`find_cut`), and look through it (`Look`).
//! 2. The looks are added up in order, which gives every piece its exact start. If a piece doesn't begin
//!    where the one before it ended, the guess was wrong: it is looked at again from there. So a wrong
//!    guess only takes time.
//! 3. Pack it (`Pairer::piece`). Releases of notes from earlier pieces are only listed.
//! 4. In order, these releases end the oldest notes held. Whoever finds the last one a piece was waiting
//!    for writes the rest of it.
//! 5. Its first chunk and its last one are written again together with its neighbours'.
//!
//! What comes out only depends on the track, not on how many threads there are or how fast.

use super::chords::{Dedup, Writer};
use super::pair::{find_cut, Cut, Look, Pairer, Parked, Releases, Start, BEHIND, LOOKAHEAD, SLOTS};
use super::{read_at, PackedTrack, ParseError, Progress, MAX_SYSEX};
use crossbeam_channel::{Receiver, Sender};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How tracks are cut. (Tests cut finer.)
#[derive(Clone, Copy, Debug)]
pub(super) struct Sizes {
    /// Tracks up to this many bytes are packed in one go.
    pub whole: usize,
    /// Bytes from one boundary to the next.
    pub piece: usize,
    /// A note that is held for this many more pieces ends there, so one that never ends can't
    /// use all the memory.
    pub held: usize,
}

/// (Bigger pieces are no faster, they fall out of the CPU's cache. 128 are 16 million events.
/// Only tracks packed in one go take over what was packed before, see `repeats`.)
pub(super) const SIZES: Sizes = Sizes { whole: 4 << 20, piece: 512 << 10, held: 128 };

/// For a midz archive: a track is read where it was unpacked, so packing bigger ones whole takes hardly more
/// memory, and more is taken over. (From a file it takes twice the memory and is no faster.)
pub(super) const MIDZ_SIZES: Sizes = Sizes { whole: 16 << 20, ..SIZES };

/// Bytes read from a file at a time. (More at once is slower.)
const READ: usize = 256 << 10;

impl Sizes {
    pub fn pieces(&self, len: usize) -> usize {
        if len > self.whole { len.div_ceil(self.piece) } else { 1 }
    }

    /// How many bytes from its boundary on a piece may need: some of the next ones', to find its end, and
    /// for a SysEx that goes on there.
    pub fn reach(&self) -> usize {
        self.piece + LOOKAHEAD + MAX_SYSEX + 64
    }
}

/// Where a track's bytes are.
pub(super) enum Bytes<'a> {
    /// In the crew's file, from here on.
    OnDisk(u64),
    /// In these buffers, one after another, the first of which begins at this byte of the track.
    Held(Vec<Held<'a>>, usize),
}

/// Some bytes in memory.
#[derive(Clone)]
pub(super) enum Held<'a> {
    Buffer(Arc<Buffer<'a>>),
    /// Of an unpacked midz block, which is in memory until all of it is packed.
    Block(midz::Piece),
    Copy(Arc<[u8]>),
}

impl Held<'_> {
    /// With `BEHIND` bytes more, if they are there.
    fn and_behind(&self) -> &[u8] {
        match self {
            Held::Block(b) => b.and_behind(BEHIND),
            _ => self,
        }
    }
}

impl std::ops::Deref for Held<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Held::Buffer(b) => &b.bytes,
            Held::Block(b) => b,
            Held::Copy(b) => b,
        }
    }
}

/// Bytes in memory that count in a budget until nobody needs them. Then the buffer is handed back.
pub(super) struct Buffer<'a> {
    pub bytes: Vec<u8>,
    pub budget: &'a super::ByteBudget,
    pub free: Option<&'a Sender<Vec<u8>>>,
}

impl Drop for Buffer<'_> {
    fn drop(&mut self) {
        self.budget.release(self.bytes.len() as u64);
        if let Some(free) = self.free {
            let _ = free.try_send(std::mem::take(&mut self.bytes));
        }
    }
}

enum Job<'a> {
    Whole { no: usize, len: usize, bytes: Bytes<'a> },
    Piece { track: Arc<Big<'a>>, k: usize, bytes: Bytes<'a> },
}

/// A track being packed in pieces.
pub(super) struct Big<'a> {
    no: usize,
    /// Its bytes: `usize::MAX` until all of them have come, if that isn't known before.
    len: AtomicUsize,
    state: Mutex<State<'a>>,
    /// A piece got its start, or must be looked at again.
    bell: Condvar,
}

struct State<'a> {
    /// Looks at pieces whose turn hasn't come. `next` is the first piece that wasn't added up, `at` where it begins.
    looks: HashMap<usize, Box<Look>>,
    next: usize,
    at: u64,
    start: Box<Start>,
    /// The track ended in the last piece added up: it is damaged there. Those behind it are empty.
    over: bool,
    /// Threads asleep until their piece has its start.
    asleep: usize,
    /// The first piece that wasn't joined, and for each channel and key the pieces its held notes are in,
    /// and how many.
    joined: usize,
    held: Vec<VecDeque<(u32, u32)>>,
    /// The first piece that may still have open notes.
    oldest: usize,
    pieces: Vec<Piece<'a>>,
    /// How many pieces there are (`usize::MAX` as `Big::len`), and how many are written.
    all: usize,
    written: usize,
    track: PackedTrack,
}

#[derive(Default)]
struct Piece<'a> {
    /// Its exact start, and where its events begin and end in the track.
    start: Option<(Box<Start>, u64, u64)>,
    parked: Option<Box<Parked<'a>>>,
    /// How many of its notes are open.
    open: usize,
    ends: Option<Ends>,
    /// Its chunks: with the one before it, its own, and at the track's end the last.
    lists: [Vec<u32>; 3],
}

/// The loose ends of a piece that is written. Without a `cut`, the end of a chunk, in it, it is all head.
struct Ends {
    cut: bool,
    head: Vec<u8>,
    tail: Vec<u8>,
}

/// Packs tracks. Hand them over in `with`.
pub(super) struct Crew<'a> {
    dedup: &'a Dedup,
    vel_levels: u8,
    sizes: Sizes,
    /// Where `Bytes::OnDisk` are.
    path: Option<&'a Path>,
    progress: &'a Progress,
    /// Something is wrong: the first such track, and why. Everyone stops.
    error: Mutex<Option<(usize, ParseError)>>,
    pub stop: AtomicBool,
    budget: Option<&'a super::ByteBudget>,
    packed: Mutex<BTreeMap<usize, PackedTrack>>,
    /// Buffers to use again. (If each piece allocated its own, all threads would wait for the
    /// allocator.)
    spare_parked: Mutex<Vec<Box<Parked<'a>>>>,
    spare_looks: Mutex<Vec<Box<Look>>>,
    spare_starts: Mutex<Vec<Box<Start>>>,
    spare_releases: Mutex<Vec<Releases>>,
}

/// What a thread of the crew works with.
struct Worker<'a> {
    pairer: Pairer<'a>,
    joins: Writer<'a>,
    bytes: Vec<u8>,
    file: Option<File>,
}

/// Takes the tracks for a crew's threads, which it starts as they are needed.
pub(super) struct Feed<'s, 'e, 'a> {
    crew: &'s Crew<'a>,
    scope: &'s std::thread::Scope<'s, 'e>,
    jobs: (Sender<Job<'a>>, Receiver<Job<'a>>),
    threads: usize,
    running: AtomicUsize,
}

impl<'s, 'a> Feed<'s, '_, 'a> {
    fn job(&self, job: Job<'a>) {
        let _ = self.jobs.0.send(job);
        if self.running.load(Relaxed) < self.threads && self.running.fetch_add(1, Relaxed) < self.threads {
            let (crew, jobs) = (self.crew, self.jobs.1.clone());
            self.scope.spawn(move || crew.work(jobs));
        }
    }

    /// Pack track `no` of `len` bytes, all of which are there.
    pub fn track(&self, no: usize, len: usize, bytes: impl Fn() -> Bytes<'a>) {
        let pieces = self.crew.sizes.pieces(len);
        if pieces == 1 {
            return self.job(Job::Whole { no, len, bytes: bytes() });
        }
        let track = self.crew.big(no, len);
        for k in 0..pieces {
            self.job(Job::Piece { track: track.clone(), k, bytes: bytes() });
        }
    }

    /// Pack piece `k` of a track, which needs `Sizes::reach` bytes from its boundary on, or all there are.
    fn piece(&self, track: &Arc<Big<'a>>, k: usize, bytes: Bytes<'a>) {
        self.job(Job::Piece { track: track.clone(), k, bytes });
    }
}

impl<'a> Crew<'a> {
    pub fn new(dedup: &'a Dedup, vel_levels: u8, sizes: Sizes, path: Option<&'a Path>, budget: Option<&'a super::ByteBudget>, progress: &'a Progress) -> Self {
        Crew {
            dedup,
            vel_levels,
            sizes,
            path,
            progress,
            error: Mutex::default(),
            stop: AtomicBool::new(false),
            budget,
            packed: Mutex::default(),
            spare_parked: Mutex::default(),
            spare_looks: Mutex::default(),
            spare_starts: Mutex::default(),
            spare_releases: Mutex::default(),
        }
    }

    /// Run `f`, which hands over tracks, and pack them on up to `threads` threads. Returns what `f` does and the
    /// packed tracks by number, or why one can't be packed.
    pub fn with<T>(&self, threads: usize, f: impl FnOnce(&Feed<'_, '_, 'a>) -> T) -> Result<(T, Vec<(usize, PackedTrack)>), ParseError> {
        let out = std::thread::scope(|scope| {
            f(&Feed { crew: self, scope, jobs: crossbeam_channel::unbounded(), threads, running: AtomicUsize::new(0) })
        });
        if let Some((_, e)) = self.error.lock().unwrap().take() {
            return Err(e);
        }
        Ok((out, std::mem::take(&mut *self.packed.lock().unwrap()).into_iter().collect()))
    }

    /// How many notes track `no` has, if it is packed.
    pub fn notes_of(&self, no: usize) -> u64 {
        self.packed.lock().unwrap().get(&no).map_or(0, |t| t.note_count)
    }

    /// Hand over a track whose bytes come from `r`: `len` of them, or all there are. It is packed as they come.
    /// Returns how many there were. (Fewer than `len`: the file is cut off.)
    pub fn stream(&self, feed: &Feed<'_, '_, 'a>, no: usize, len: Option<usize>, r: &mut dyn Read, budget: &'a super::ByteBudget, spare: (&'a Sender<Vec<u8>>, &Receiver<Vec<u8>>)) -> Result<usize, ParseError> {
        let size = self.sizes.piece;
        let need = self.sizes.reach().div_ceil(size);
        // The buffers read that the next piece needs, and that piece.
        let (mut buffers, mut k, mut got) = (VecDeque::new(), 0, 0);
        let mut track = None;
        loop {
            let want = len.map_or(size, |len| size.min(len - got));
            if !budget.acquire(want as u64) {
                return Ok(got); // (something is wrong elsewhere)
            }
            let mut bytes = spare.1.try_recv().unwrap_or_default();
            bytes.resize(want, 0);
            let mut have = 0;
            while have < want {
                match r.read(&mut bytes[have..])? {
                    0 => break,
                    n => have += n,
                }
            }
            bytes.truncate(have);
            budget.release((want - have) as u64);
            got += have;
            if have > 0 {
                buffers.push_back(Held::Buffer(Arc::new(Buffer { bytes, budget, free: Some(spare.0) })));
            }
            let over = have < want || len == Some(got);
            if track.is_none() {
                if over && self.sizes.pieces(got) == 1 {
                    let buffers: Vec<_> = buffers.into();
                    feed.track(no, got, || Bytes::Held(buffers.clone(), 0));
                    return Ok(got);
                }
                if self.sizes.pieces(got) == 1 {
                    continue;
                }
                track = Some(self.big(no, len.unwrap_or(usize::MAX)));
            }
            let track = track.as_ref().unwrap();
            if over {
                track.cut(got, self.sizes);
            }
            while buffers.len() >= need || over && !buffers.is_empty() {
                feed.piece(track, k, Bytes::Held(buffers.iter().take(need).cloned().collect(), k * size));
                buffers.pop_front();
                k += 1;
            }
            if over {
                return Ok(got);
            }
        }
    }

    /// Hand over a track of `len` bytes that comes as units of a midz archive: `first`, and what `next`
    /// gives. Whoever packs a piece of it reads the unpacked blocks. If `next` fails, the track ends there: how
    /// many bytes it has, and why.
    pub fn units(&self, feed: &Feed<'_, '_, 'a>, no: usize, mut len: usize, first: midz::Piece, next: &mut dyn FnMut() -> Result<midz::Piece, ParseError>) -> (usize, Option<ParseError>) {
        let mut failed = None;
        let mut pieces = self.sizes.pieces(len);
        let track = (pieces > 1).then(|| self.big(no, len));
        // What the next piece needs: from byte `from` of the track on, up to `got`.
        let (mut held, mut from, mut got) = (vec![Held::Block(first)], 0, 0);
        got += held[0].len();
        let mut k = 0;
        while k < pieces {
            let begin = k * self.sizes.piece;
            let mut end = if pieces == 1 { len } else { len.min(begin + self.sizes.reach()) };
            while got < end {
                // The next unit may be in a block that only comes when the ones before are dropped.
                let mut rest = Vec::with_capacity(end - begin);
                for h in std::mem::take(&mut held) {
                    let skip = begin.saturating_sub(from).min(h.len());
                    rest.extend_from_slice(&h[skip..]);
                    from += h.len();
                }
                from = got - rest.len();
                held.push(Held::Copy(rest.into()));
                match next() {
                    Ok(unit) => {
                        got += unit.len();
                        held.push(Held::Block(unit));
                    }
                    Err(e) => {
                        // (`got` is behind `begin`: the piece before this one needed more than that)
                        (failed, len, end) = (Some(e), got, got);
                        if let Some(track) = &track {
                            track.cut(len, self.sizes);
                            pieces = len.div_ceil(self.sizes.piece).max(1);
                        }
                    }
                }
            }
            let bytes = Bytes::Held(held.clone(), from);
            match &track {
                Some(track) => feed.piece(track, k, bytes),
                None => feed.job(Job::Whole { no, len, bytes }),
            }
            while held.len() > 1 && from + held[0].len() <= begin + self.sizes.piece {
                from += held.remove(0).len();
            }
            k += 1;
        }
        (len, failed)
    }

    fn big(&self, no: usize, len: usize) -> Arc<Big<'a>> {
        let state = State {
            looks: HashMap::new(),
            next: 0,
            at: 0,
            start: Box::default(),
            over: false,
            asleep: 0,
            joined: 0,
            held: vec![VecDeque::new(); SLOTS],
            oldest: 0,
            pieces: Vec::new(),
            all: if len == usize::MAX { len } else { self.sizes.pieces(len) },
            written: 0,
            track: PackedTrack::default(),
        };
        Arc::new(Big { no, len: AtomicUsize::new(len), state: Mutex::new(state), bell: Condvar::new() })
    }

    fn fail(&self, no: usize, e: ParseError) {
        let mut error = self.error.lock().unwrap();
        if error.as_ref().is_none_or(|first| no < first.0) {
            *error = Some((no, e));
        }
        self.stop.store(true, Relaxed);
        if let Some(budget) = self.budget {
            budget.close();
        }
    }

    fn work(&self, jobs: Receiver<Job<'a>>) {
        let mut me = Worker { pairer: Pairer::new(self.dedup, self.vel_levels), joins: Writer::new(self.dedup), bytes: Vec::new(), file: None };
        for job in jobs {
            if self.stop.load(Relaxed) {
                continue;
            }
            let (no, done) = match &job {
                Job::Whole { no, len, bytes } => (*no, self.whole(&mut me, *no, *len, bytes)),
                Job::Piece { track, k, bytes } => (track.no, self.pack(&mut me, track, *k, bytes)),
            };
            if let Err(e) = done {
                self.fail(no, e);
            }
        }
    }

    /// The bytes `from..to` of a track and `BEHIND` more: where they are if they are in one buffer, or else copied
    /// to `copy`.
    fn load<'b>(&self, copy: &'b mut Vec<u8>, file: &mut Option<File>, bytes: &'b Bytes<'a>, from: usize, to: usize) -> Result<&'b [u8], ParseError> {
        let have = to - from;
        if let Bytes::Held(buffers, first) = bytes {
            let mut at = *first;
            for b in buffers {
                if let Some(there) = b.and_behind().get(from - at..to - at + BEHIND) {
                    return Ok(there);
                }
                at += b.len();
                if at > from {
                    break;
                }
            }
        }
        if copy.len() < have + BEHIND {
            copy.resize(have + BEHIND, 0);
        }
        let mut out = &mut copy[..have];
        match bytes {
            Bytes::OnDisk(track) => {
                let file = match file {
                    Some(f) => f,
                    none => none.insert(File::open(self.path.expect("a file"))?),
                };
                let mut from = track + from as u64;
                while !out.is_empty() {
                    let part = out.split_off_mut(..READ.min(out.len())).unwrap();
                    read_at(file, from, part)?;
                    from += part.len() as u64;
                }
            }
            Bytes::Held(buffers, first) => {
                let mut skip = from - first;
                for b in buffers {
                    let before = skip.min(b.len());
                    skip -= before;
                    let b = &b[before..];
                    let n = b.len().min(out.len());
                    out.split_off_mut(..n).unwrap().copy_from_slice(&b[..n]);
                }
                assert!(out.is_empty(), "a piece without all its bytes");
            }
        }
        Ok(&copy[..have + BEHIND])
    }

    fn whole(&self, me: &mut Worker<'a>, no: usize, len: usize, bytes: &Bytes<'a>) -> Result<(), ParseError> {
        let w = self.load(&mut me.bytes, &mut me.file, bytes, 0, len)?;
        if let Bytes::OnDisk(_) = bytes {
            self.progress.add(len as u64)?;
        }
        me.pairer.track(w, len);
        let (count, tick, tempos) = me.pairer.found();
        let mut track = PackedTrack { end_tick: tick, note_count: count, tempos: tempos.drain(..).collect(), refs: std::mem::take(&mut me.pairer.out.refs), damaged: me.pairer.damaged, ..Default::default() };
        track.add(&me.pairer.out);
        self.done(no, len, track);
        Ok(())
    }

    fn done(&self, no: usize, len: usize, track: PackedTrack) {
        self.progress.track_done(len as u64, 1, track.note_count);
        self.packed.lock().unwrap().insert(no, track);
    }

    fn pack(&self, me: &mut Worker<'a>, track: &Big<'a>, k: usize, bytes: &Bytes<'a>) -> Result<(), ParseError> {
        let size = self.sizes.piece;
        let (boundary, len) = (k * size, track.len.load(Relaxed));
        let last = (k + 1) * size >= len;
        let have = (size + LOOKAHEAD).min(len - boundary);
        let mut w = self.load(&mut me.bytes, &mut me.file, bytes, boundary, boundary + have)?;
        let own = size.min(have);
        if let Bytes::OnDisk(_) = bytes {
            self.progress.add(own as u64)?;
        }
        let after = len - boundary - have;
        let begin = if k == 0 { Cut { at: 0, running: None, blind: false } } else { find_cut(&w[..LOOKAHEAD.min(have)]) };
        let end = if last { have } else { size + find_cut(&w[size..have]).at };

        // The look. If there is no guess where to begin, or it makes no sense from there, it has to wait
        // until that is known.
        let mut look = (!begin.blind).then(|| {
            let mut look = self.spare_looks.lock().unwrap().pop().unwrap_or_default();
            look.at(w, have, after, begin.at, begin.running.unwrap_or(0), end);
            look.assumed = begin.running;
            (!look.damaged).then_some(look)
        }).flatten();
        let (start, from, to) = loop {
            let mut state = track.state.lock().unwrap();
            if let Some(look) = look.take() {
                state.looks.insert(k, look);
            }
            state.add_up(size, self);
            if state.asleep > 0 {
                track.bell.notify_all();
            }
            let since = Instant::now();
            let again = loop {
                if let Some(start) = state.piece(k).start.take() {
                    break Err(start);
                }
                if state.over && k >= state.next {
                    break Err((state.start.clone(), boundary as u64, boundary as u64));
                }
                if state.next == k {
                    break Ok((state.at as usize, state.start.running));
                }
                if self.stop.load(Relaxed) {
                    return Ok(());
                }
                // It mostly takes just a moment. (Sleeping has to be told to stop, too.)
                if since.elapsed() < Duration::from_micros(60) {
                    drop(state);
                    for _ in 0..200 {
                        std::hint::spin_loop();
                    }
                    state = track.state.lock().unwrap();
                } else {
                    state.asleep += 1;
                    state = track.bell.wait_timeout(state, Duration::from_millis(20)).unwrap().0;
                    state.asleep -= 1;
                }
            };
            drop(state);
            match again {
                Err(start) => break start,
                Ok((from, running)) => {
                    self.progress.wrong_cuts.fetch_add(1, Relaxed);
                    let mut again = self.spare_looks.lock().unwrap().pop().unwrap_or_default();
                    again.at(w, have, after, from - boundary, running, end);
                    look = Some(again);
                }
            }
        };
        // (If the track turned out shorter than it said, the last payload may end behind it.)
        let (from, mut to) = (from as usize - boundary, (to as usize - boundary).min(len - boundary));
        if to > have {
            // Its last event goes on: a SysEx that is kept is needed whole. Other payloads are not.
            let more = to.min(have + MAX_SYSEX + 64);
            w = self.load(&mut me.bytes, &mut me.file, bytes, boundary, boundary + more)?;
            to = more;
        }
        let after = len - boundary - to;
        let mut parked = self.spare_parked.lock().unwrap().pop().unwrap_or_else(|| Box::new(Parked::new(self.dedup)));
        parked.releases = self.spare_releases.lock().unwrap().pop().unwrap_or_default();
        me.pairer.piece(w, from.min(to), to, after, &start, &mut parked);
        self.spare_starts.lock().unwrap().push(start);
        self.progress.live_notes.fetch_add(parked.count, Relaxed);
        self.progress.live_bytes.fetch_add(own as u64, Relaxed);

        parked.tighten();
        let mut ready = Vec::new();
        track.state.lock().unwrap().join(k, parked, self, &mut ready);
        for (k, parked) in ready {
            self.write(me, track, k, parked);
        }
        Ok(())
    }

    /// Write the rest of a piece, and its loose ends with those of its neighbours if they are written.
    fn write(&self, me: &mut Worker<'a>, track: &Big<'a>, k: usize, mut parked: Box<Parked<'a>>) {
        me.pairer.finish(&mut parked);
        self.spare_parked.lock().unwrap().push(parked);
        let out = &mut me.pairer.out;
        let cut = !out.loose;
        let ends = if cut { Ends { cut, head: std::mem::take(&mut out.head), tail: out.take_rest() } } else { Ends { cut, head: out.take_rest(), tail: Vec::new() } };
        let list = std::mem::take(&mut out.refs);

        let mut state = track.state.lock().unwrap();
        state.track.add(out);
        let piece = state.piece(k);
        (piece.lists[1], piece.ends) = (list, Some(ends));
        let joins = [state.loose(k, true), if cut { state.loose(k, false) } else { None }];
        drop(state);
        let mut written = Vec::new();
        for (k, list, parts) in joins.into_iter().flatten() {
            me.joins.rewrite(&parts);
            written.push((k, list, std::mem::take(&mut me.joins.refs), me.joins.written));
        }

        let mut state = track.state.lock().unwrap();
        for (k, list, refs, bytes) in written {
            state.pieces[k].lists[list] = refs;
            state.track.logical_bytes += bytes;
        }
        state.written += 1;
        if state.written == state.all {
            let mut done = std::mem::take(&mut state.track);
            done.refs = state.pieces.iter_mut().flat_map(|p| std::mem::take(&mut p.lists)).flatten().collect();
            drop(state);
            self.progress.live_notes.fetch_sub(done.note_count, Relaxed);
            let len = track.len.load(Relaxed);
            self.progress.live_bytes.fetch_sub(len as u64, Relaxed);
            self.done(track.no, len, done);
        }
    }
}

impl Big<'_> {
    /// Its bytes end here, not where it said. (More than one piece of them, some of which nobody has yet.)
    fn cut(&self, len: usize, sizes: Sizes) {
        self.state.lock().unwrap().all = len.div_ceil(sizes.piece).max(1);
        self.len.store(len, Relaxed);
    }
}

impl<'a> State<'a> {
    fn piece(&mut self, k: usize) -> &mut Piece<'a> {
        if k >= self.pieces.len() {
            self.pieces.resize_with(k + 1, Piece::default);
        }
        &mut self.pieces[k]
    }

    /// The loose ends that belong together with the head of piece `k`, or with its tail: from the last cut
    /// before to the next one. Also in which of a piece's lists they go. None if some aren't written yet.
    fn loose(&mut self, k: usize, head: bool) -> Option<(usize, usize, Vec<Vec<u8>>)> {
        let cut = |k: usize| self.pieces.get(k).and_then(|p| p.ends.as_ref()).map(|e| e.cut);
        // They are the tail of piece `from - 1` (if there is one) and the heads from there up to piece `to`.
        let (mut from, mut to) = if head { (k, k) } else { (k + 1, k + 1) };
        while from > 0 && !cut(from - 1)? {
            from -= 1;
        }
        while to < self.all && !cut(to)? {
            to += 1;
        }
        let mut parts = Vec::with_capacity(to + 2 - from);
        if from > 0 {
            parts.push(std::mem::take(&mut self.pieces[from - 1].ends.as_mut()?.tail));
        }
        for p in &mut self.pieces[from..self.all.min(to + 1)] {
            parts.push(std::mem::take(&mut p.ends.as_mut()?.head));
        }
        Some(if to < self.all { (to, 0, parts) } else { (to - 1, 2, parts) })
    }

    /// Add up the looks whose turn it is.
    fn add_up(&mut self, size: usize, crew: &Crew<'a>) {
        while let Some(look) = self.looks.remove(&self.next).filter(|_| !self.over) {
            let boundary = (self.next * size) as u64;
            let wrong = boundary + look.from as u64 != self.at || look.assumed.is_some_and(|r| r != self.start.running);
            if !wrong {
                let mut start = crew.spare_starts.lock().unwrap().pop().unwrap_or_default();
                *start = (*self.start).clone();
                let to = boundary + look.to as u64;
                let at = self.at;
                self.piece(self.next).start = Some((start, at, to));
                let s = &mut *self.start;
                for (held, (need, left)) in s.held.iter_mut().zip(look.need.iter().zip(&look.left)) {
                    *held = left + held.saturating_sub(*need);
                }
                s.last = look.last.map_or(s.last, |t| s.tick + t);
                (s.tick, s.running) = (s.tick + look.ticks, look.running);
                (self.at, self.next) = (to, self.next + 1);
                (self.over, self.track.damaged) = (look.damaged, look.damaged);
            }
            crew.spare_looks.lock().unwrap().push(look);
            if wrong {
                return;
            }
        }
    }

    /// Piece `k` is packed but for what is open. In order, the releases in each piece end the oldest notes held:
    /// `ready` gets the pieces that have all ends then.
    fn join(&mut self, k: usize, parked: Box<Parked<'a>>, crew: &Crew<'a>, ready: &mut Vec<(usize, Box<Parked<'a>>)>) {
        self.piece(k).parked = Some(parked);
        while let Some(mut now) = self.pieces.get_mut(self.joined).and_then(|p| p.parked.take()) {
            let n = self.joined;
            self.joined += 1;
            for (slot, tick) in now.releases.iter() {
                self.end(slot, tick, ready);
            }
            // (The piece may wait for long: another one has use for these.)
            let mut releases = std::mem::take(&mut now.releases);
            releases.clear();
            crew.spare_releases.lock().unwrap().push(releases);
            for &(tick, us) in &now.tempos {
                self.track.tempos.push(tick, us);
            }
            self.track.note_count += now.count;
            self.track.end_tick = now.tick;
            let tick = now.tick;
            for slot in now.open() {
                match self.held[slot as usize].back_mut() {
                    Some(last) if last.0 == n as u32 => last.1 += 1,
                    _ => self.held[slot as usize].push_back((n as u32, 1)),
                }
            }
            self.pieces[n].open = now.open().len();
            if self.pieces[n].open == 0 {
                ready.push((n, now));
            } else {
                self.pieces[n].parked = Some(now);
            }
            // Too much waits behind the oldest ones' notes: they end here.
            while self.oldest + crew.sizes.held < n {
                let old = self.oldest;
                self.oldest += 1;
                if let Some(parked) = &self.pieces[old].parked {
                    let mut slots: Vec<u16> = parked.open().collect();
                    slots.sort_unstable();
                    slots.dedup();
                    for slot in slots {
                        while self.held[slot as usize].front().is_some_and(|f| f.0 == old as u32) {
                            self.end(slot, tick, ready);
                        }
                    }
                }
            }
        }
        if self.joined == self.all {
            // What is still held was never released.
            for (k, p) in self.pieces.iter_mut().enumerate() {
                ready.extend(p.parked.take().map(|parked| (k, parked)));
            }
        }
    }

    /// The oldest note held on a channel and key ends. (There may be none: it was ended before its release.)
    fn end(&mut self, slot: u16, tick: u64, ready: &mut Vec<(usize, Box<Parked<'a>>)>) {
        let held = &mut self.held[slot as usize];
        let Some((k, notes)) = held.front_mut() else { return };
        let k = *k;
        *notes -= 1;
        if *notes == 0 {
            held.pop_front();
        }
        let piece = &mut self.pieces[k as usize];
        piece.parked.as_mut().expect("a piece with open notes").ends.push(slot, tick);
        piece.open -= 1;
        if piece.open == 0 {
            ready.extend(piece.parked.take().map(|parked| (k as usize, parked)));
        }
    }
}
