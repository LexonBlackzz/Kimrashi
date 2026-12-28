//! From the bytes of a track, or of a piece of one, to its moments: finds the events, pairs notes
//! with their releases, and puts what is struck at once together as chords (see `chords`).

use super::chords::{Chord, Dedup, Writer};
use super::repeats::{marks, part, put, Counted, Key, Mark, Run, APART, NEVER, SAMPLE};
use std::ops::Range;
use super::{ParseError, MAX_SYSEX};
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// A channel and a key: channel * 256 + key.
pub(super) const SLOTS: usize = 16 * 256;

/// Bytes behind the ones to read that must be there, whatever they are.
pub(super) const BEHIND: usize = 16;

/// Bytes read between two looks at which notes are complete.
const SLICE: usize = 16 << 10;

// ------------------------------------------------------------------
// Events
// ------------------------------------------------------------------

pub(super) enum Event {
    Channel { status: u8, d1: u8, d2: u8 },
    Tempo(u32),
    /// Status (0xF0 or 0xF7), and where its payload is. Only what is worth keeping.
    SysEx { status: u8, at: usize, len: usize },
    /// An event that isn't kept (text, other metas, empty or oversized SysEx).
    Skipped,
}

/// The event at `p` of `w`: the ticks before it, and where the next one is. The track goes on for
/// `after` bytes behind `w`, where a payload may end. (Only channel events set the running status.) If the next one
/// is behind the end of the track, this one's payload is cut off: then it is `Skipped`, unless it is a tempo.
pub(super) fn event(w: &[u8], p: usize, after: usize, running: &mut u8) -> Result<(u64, Event, usize), ParseError> {
    let (delta, used) = number(&w[p..])?;
    let mut at = p + used;
    let mut status = *w.get(at).ok_or("Unexpected end of track while reading status/data")?;
    if status & 0x80 == 0 {
        status = *running;
    } else {
        if status < 0xF0 {
            *running = status;
        }
        at += 1;
    }
    let (event, next) = match status {
        0x80..=0xBF | 0xE0..=0xEF => {
            let Some(&[d1, d2]) = w.get(at..at + 2) else { return Err("Unexpected end of track in 2-byte MIDI event".into()) };
            // A note's key keeps all 8 bits: 256-key files have keys 128..255 there (behind a
            // status byte of their own). All other data has 7.
            let d1 = if status & 0xE0 == 0x80 { d1 } else { d1 & 0x7F };
            (Event::Channel { status, d1, d2: d2 & 0x7F }, at + 2)
        }
        0xC0..=0xDF => {
            let &d1 = w.get(at).ok_or("Unexpected end of track in 1-byte MIDI event")?;
            (Event::Channel { status, d1: d1 & 0x7F, d2: 0 }, at + 1)
        }
        0xF0 | 0xF7 => {
            let (len, used) = number(&w[at..])?;
            let (at, len) = (at + used, len as usize);
            let all_there = at + len <= w.len() + after;
            (if (1..=MAX_SYSEX).contains(&len) && all_there { Event::SysEx { status, at, len } } else { Event::Skipped }, at + len)
        }
        0xFF => {
            let kind = *w.get(at).ok_or("Unexpected end of track in meta type")?;
            let (len, used) = number(&w[at + 1..])?;
            let (at, len) = (at + 1 + used, len as usize);
            let event = if kind == 0x51 && len >= 3 {
                let d = w.get(at..at + 3).ok_or("Unexpected end of track in meta data")?;
                Event::Tempo(u32::from_be_bytes([0, d[0], d[1], d[2]]))
            } else {
                Event::Skipped
            };
            (event, at + len)
        }
        _ => return Err(format!("Unknown MIDI status byte: 0x{status:X}").into()),
    };
    Ok((delta, event, next))
}

/// A number of up to 4 bytes, 7 bits each, and how many it has.
#[inline]
fn number(b: &[u8]) -> Result<(u64, usize), ParseError> {
    let mut v = 0;
    for (i, &b) in b.iter().enumerate().take(4) {
        v = v << 7 | (b & 0x7F) as u64;
        if b & 0x80 == 0 {
            return Ok((v, i + 1));
        }
    }
    Err("Invalid VLV (more than 4 bytes)".into())
}

/// Which of the four 4-byte groups at `p` are note events without a wait and with a status
/// of their own (delta 0, status 0x8n or 0x9n, a key, a velocity below 128): all, or not.
#[inline(always)]
unsafe fn four_notes(p: *const u8) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let found = _mm_and_si128(_mm_loadu_si128(p as *const __m128i), _mm_set1_epi32(0x8000_E0FFu32 as i32));
        _mm_movemask_epi8(_mm_cmpeq_epi8(found, _mm_set1_epi32(0x0000_8000))) == 0xFFFF
    }
    #[cfg(not(target_arch = "x86_64"))]
    plain::four_notes(p)
}

/// Which of the four at `p` are note-ons (`is_on`), a bit each.
#[inline(always)]
unsafe fn four_on(p: *const u8) -> i32 {
    #[cfg(target_arch = "x86_64")]
    {
        let v = _mm_loadu_si128(p as *const __m128i);
        let on = _mm_movemask_ps(_mm_castsi128_ps(_mm_slli_epi32::<19>(v)));
        on & !_mm_movemask_ps(_mm_castsi128_ps(_mm_cmpeq_epi32(_mm_srli_epi32::<24>(v), _mm_setzero_si128())))
    }
    #[cfg(not(target_arch = "x86_64"))]
    plain::four_on(p)
}

/// Write an open note, in one go where the CPU can.
#[inline(always)]
unsafe fn new_note(at: *mut Note, what: u32) {
    #[cfg(target_arch = "x86_64")]
    (at as *mut __m128i).write(_mm_set_epi32(0, 0, NONE as i32, what as i32));
    #[cfg(not(target_arch = "x86_64"))]
    at.write(Note { what, next: NONE, end: 0 });
}

/// The same for any CPU.
#[cfg(any(test, not(target_arch = "x86_64")))]
mod plain {
    pub unsafe fn four_notes(p: *const u8) -> bool {
        let every = |x: u32| (0..4).fold(0u128, |all, k| all | (x as u128) << (32 * k));
        (p as *const u128).read_unaligned() & every(0x8000_E0FF) == every(0x8000)
    }

    pub unsafe fn four_on(p: *const u8) -> i32 {
        (0..4).fold(0, |on, k| on | (super::is_on((p as *const u32).add(k).read_unaligned()) as i32) << k)
    }

    pub fn keys_with(counts: &[u8; 128], count: u8) -> u128 {
        counts.iter().enumerate().fold(0, |keys, (k, &c)| keys | ((c == count) as u128) << k)
    }
}

/// Is `e` a note event with a wait of one byte and a status of its own?
#[inline(always)]
fn one_note(e: u32) -> bool {
    e & 0x8000_E080 == 0x8000
}

/// The channel and key of such an event.
#[inline(always)]
fn slot(e: u32) -> usize {
    ((e >> 16 & 0xFF) | (e & 0xF00)) as usize
}

/// Is it a note-on? (With velocity 0 it is a release.)
#[inline(always)]
fn is_on(e: u32) -> bool {
    e & 0x1000 != 0 && e >> 24 != 0
}

// ------------------------------------------------------------------
// Notes to chords
// ------------------------------------------------------------------

const NONE: u32 = u32::MAX;
const CLOSED: u32 = u32::MAX - 1;

/// Longest length of a note in ticks. (A longer one, 9 s at 60 million BPM and weeks at a sane
/// tempo, ends there.)
const LONGEST: u64 = u32::MAX as u64 - 2;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Note {
    /// Status, key << 8, velocity << 16.
    what: u32,
    /// The next open note of its channel and key, or `NONE`. `CLOSED` once it has ended.
    next: u32,
    end: u64,
}

const NO_NOTE: Note = Note { what: 0, next: CLOSED, end: 0 };

/// One place of the track: the notes from `first` on, up to where the next place begins, or
/// another event (`what`, not 0: status, data << 8; of a SysEx its number << 8).
#[derive(Clone, Copy)]
struct Spot {
    tick: u64,
    first: u32,
    what: u32,
}

/// `Spot::what` of a mark (see `repeats`): a chunk ends there.
const MARK: u32 = 1;

/// Most notes held at a mark.
const HELD_MOST: usize = 128;

/// The marks of the track so far.
#[derive(Default)]
struct Trace {
    run: Run,
    /// The new ones among them.
    at: Vec<Place>,
    /// So many of those have their releases, and so many are written up to.
    filled: usize,
    passed: usize,
    /// The last one hasn't ended, and what is written now comes behind a new one.
    open: bool,
    writing: bool,
    /// What `out` had at the last one, its chunks and counts.
    refs: usize,
    counted: Counted,
}

/// Of a new mark: its number, where it is, its tick, how many notes came before it, how many of those it holds are
/// from a passage taken over, how many of their releases were listed, and how many tempo changes there were.
struct Place {
    mark: usize,
    p: usize,
    tick: u64,
    n: u32,
    before: usize,
    listed: usize,
    tempos: usize,
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Counts([u8; 128]);

/// SysEx of a piece: each one's status, and where its payload is.
#[derive(Default)]
struct Payloads {
    list: Vec<(u8, u32, u32)>,
    bytes: Vec<u8>,
}

/// Where a piece begins, and what it must know of the track before it.
#[derive(Clone)]
pub(super) struct Start {
    /// Tick of the last event, and of the last one that became a moment.
    pub tick: u64,
    pub last: u64,
    pub running: u8,
    /// Notes held on each channel and key.
    pub held: [u32; SLOTS],
}

impl Default for Start {
    fn default() -> Self {
        Start { tick: 0, last: 0, running: 0, held: [0; SLOTS] }
    }
}

/// Releases: a channel and key each, and its tick. Millions can wait for their notes, or the notes
/// for them, and mostly many have the same tick: it is there once.
#[derive(Default)]
pub(super) struct Releases {
    slots: Vec<u16>,
    /// A tick, and how many have it.
    ticks: Vec<(u64, u32)>,
}

impl Releases {
    #[inline]
    pub fn push(&mut self, slot: u16, tick: u64) {
        self.slots.push(slot);
        match self.ticks.last_mut() {
            Some(last) if last.0 == tick => last.1 += 1,
            _ => self.ticks.push((tick, 1)),
        }
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.ticks.clear();
    }

    fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (u16, u64)> + '_ {
        let ticks = self.ticks.iter().flat_map(|&(tick, n)| std::iter::repeat_n(tick, n as usize));
        self.slots.iter().copied().zip(ticks)
    }
}

/// Does the work, one piece or track at a time. Its buffers stay for the next.
pub(super) struct Pairer<'a> {
    pub out: Writer<'a>,
    /// Notes wait here for their release, in a ring: number `i` is at `i & mask`. Up to `done`
    /// they are written, up to `closed` all have ended, and there are `n`.
    notes: Vec<Note>,
    mask: u32,
    n: u32,
    done: u32,
    closed: u32,
    /// The first and the last open note of each channel and key.
    open: Box<[[u32; 2]; SLOTS]>,
    /// The places not written yet are those from `spot` on.
    spots: Vec<Spot>,
    spot: usize,
    tick: u64,
    running: u8,
    /// How many notes from before the piece (or in a passage taken over) are held on each channel and key, and in all.
    /// They end first: their releases are only listed.
    held: Box<[u32; SLOTS]>,
    held_all: u64,
    releases: Releases,
    trace: Trace,
    /// No mark before this byte. `marked`: there is one where `walk` stopped.
    mark_from: usize,
    marked: bool,
    /// Up to this byte it is like an earlier passage, but no more of that can be taken over: some notes are held for
    /// too long. (Without this, it would be compared again from every mark in it.)
    alike: usize,
    /// What came before this byte is taken in.
    p: usize,
    /// The track ended at a byte that is no event, or in the middle of one.
    pub damaged: bool,
    /// Notes of passages taken over.
    pub taken: u64,
    /// The channels and keys up to the last mark.
    carry: (u16, [u128; 2]),
    scratch: Vec<(u16, u32)>,
    passage: Run,
    /// Scratch for `finish`: the next open note of the same channel and key.
    next_open: Vec<u32>,
    tempos: Vec<(u64, u32)>,
    payloads: Payloads,
    /// What each velocity becomes, if they are to change.
    levels: Option<[u8; 128]>,
    /// The groups of a moment: notes that share all but their key. `table` finds them (0: free),
    /// `ids` says what they share, and `counts` how often each key is in one. The first is not used.
    table: Vec<u32>,
    ids: Vec<u64>,
    counts: Vec<Counts>,
    groups: usize,
    /// Counts that went past 255, by group and key.
    over: Vec<(u32, u8)>,
    order: Vec<(u64, u32)>,
    chords: Vec<Chord>,
}

impl<'a> Pairer<'a> {
    pub fn new(dedup: &'a Dedup, vel_levels: u8) -> Self {
        let ring = 1 << 15;
        let levels = (vel_levels < 127).then(|| std::array::from_fn(|v| super::quantize_velocity(v as u8, vel_levels)));
        Pairer {
            out: Writer::new(dedup),
            notes: vec![NO_NOTE; ring + 1],
            mask: ring as u32 - 1,
            n: 0,
            done: 0,
            closed: 0,
            open: vec![[NONE; 2]; SLOTS].into_boxed_slice().try_into().unwrap(),
            spots: Vec::new(),
            spot: 0,
            tick: 0,
            running: 0,
            held: vec![0; SLOTS].into_boxed_slice().try_into().unwrap(),
            held_all: 0,
            releases: Releases::default(),
            trace: Trace::default(),
            mark_from: 0,
            p: 0,
            damaged: false,
            alike: 0,
            marked: false,
            taken: 0,
            carry: Default::default(),
            scratch: Vec::new(),
            passage: Run::default(),
            next_open: Vec::new(),
            tempos: Vec::new(),
            payloads: Payloads::default(),
            levels,
            table: vec![0; 1024],
            ids: vec![u64::MAX; 512],
            counts: vec![Counts([0; 128]); 512],
            groups: 1,
            over: Vec::new(),
            order: Vec::new(),
            chords: Vec::new(),
        }
    }

    /// Pack a whole track, the first `len` bytes of `w` (which has `BEHIND` more).
    pub fn track(&mut self, w: &[u8], len: usize) {
        self.held.fill(0);
        self.begin(0, 0, 0);
        (self.mark_from, self.alike) = (0, 0);
        self.read(w, 0, len, 0);
        self.end_trace(w, len);
        self.drain(true);
        self.out.flush();
        self.add_carry();
    }

    /// After `track` or `piece`: how many notes began, the tick it ended at, and its tempo changes.
    pub fn found(&mut self) -> (u64, u64, &mut Vec<(u64, u32)>) {
        (self.n as u64 + self.taken, self.tick, &mut self.tempos)
    }

    /// Everything as at the start of a piece. (`held` is set.)
    fn begin(&mut self, tick: u64, running: u8, last: u64) {
        self.held_all = self.held.iter().map(|&h| h as u64).sum();
        self.open.fill([NONE; 2]);
        (self.n, self.done, self.closed, self.spot) = (0, 0, 0, 0);
        (self.tick, self.running, self.damaged) = (tick, running, false);
        self.spots.clear();
        self.spots.push(Spot { tick, first: 0, what: 0 });
        self.releases.clear();
        (self.taken, self.carry, self.marked, self.mark_from) = (0, Default::default(), false, usize::MAX);
        self.tempos.clear();
        self.payloads.list.clear();
        self.payloads.bytes.clear();
        self.out.start(last);
        self.begin_trace();
    }

    fn begin_trace(&mut self) {
        let t = &mut self.trace;
        t.run.clear();
        t.at.clear();
        (t.filled, t.passed, t.open, t.writing) = (0, 0, false, false);
    }

    /// `walk` stopped where there may be a mark. Take over what follows as long as it was packed before, then
    /// mark where that ends. Where to go on.
    #[inline(never)]
    fn mark(&mut self, w: &[u8], mut p: usize, end: usize) -> usize {
        loop {
            self.mark_from = p + APART;
            if p + SAMPLE > end {
                return p;
            }
            let Some((key, since)) = self.key(&w[p..p + SAMPLE]) else { return p };
            if p >= self.alike {
                // It may be from this track itself.
                if let Some(i) = self.trace.run.marks.iter().position(|m| m.key == key) {
                    let (len, marks) = self.trace.run.same(i, &w[p..end]);
                    self.alike = p + len;
                    if let Some(marks) = marks {
                        let mut passage = std::mem::take(&mut self.passage);
                        passage.clear();
                        passage.take(&self.trace.run, marks.start..marks.end + 1);
                        p += self.take_over(w, p, &passage, 0..marks.len());
                        self.passage = passage;
                        continue;
                    }
                }
                if let Some((run, i)) = self.out.dedup.repeats.find(key) {
                    let (len, marks) = run.same(i, &w[p..end]);
                    self.alike = self.alike.max(p + len);
                    if let Some(marks) = marks {
                        p += self.take_over(w, p, &run, marks);
                        continue;
                    }
                }
            }
            let before = self.scratch.iter().take_while(|h| h.1 == NONE).count();
            let place = Place { mark: 0, p, tick: self.tick, n: self.n, before, listed: self.releases.len(), tempos: self.tempos.len() };
            self.end_mark(w, p);
            let t = &mut self.trace;
            t.at.push(Place { mark: t.run.marks.len(), ..place });
            let held = put(&mut t.run.held, &self.scratch);
            t.run.marks.push(Mark { key, running: self.running, since, ticks: 0, len: 0, bytes: (0, 0, 0), over: NEVER, counted: Counted::default(), held, refs: 0..0, tempos: 0..0 });
            t.open = true;
            self.spots.extend([Spot { tick: self.tick, first: self.n, what: MARK }, Spot { tick: self.tick, first: self.n, what: 0 }]);
            return p;
        }
    }

    /// What to find this place by, and how long ago the last moment was. `scratch` has the notes held (`NONE`: from
    /// a passage taken over).
    fn key(&mut self, sample: &[u8]) -> Option<(Key, u64)> {
        self.scratch.clear();
        if self.held_all > 0 {
            if self.held_all > HELD_MOST as u64 {
                return None;
            }
            for (slot, &n) in self.held.iter().enumerate() {
                self.scratch.extend(std::iter::repeat_n((slot as u16, NONE), n as usize));
            }
        }
        for (slot, &[first, _]) in self.open.iter().enumerate() {
            let mut i = first;
            while i != NONE {
                self.scratch.push((slot as u16, i));
                i = self.notes[(i & self.mask) as usize].next;
            }
            if self.scratch.len() > HELD_MOST {
                return None;
            }
        }
        let mut last = self.n;
        let since = self.spots[self.spot..].iter().rev().find(|s| {
            let some = last > s.first || s.what > MARK;
            last = s.first;
            some
        }).map_or(self.out.tick, |s| s.tick);
        let since = self.tick - since;
        // (their order doesn't matter)
        let sum = |k: u64| self.scratch.iter().fold(0u64, |sum, h| sum.wrapping_add(super::chords::mix(h.0 as u64, k)));
        let bytes = super::raw_key(sample);
        let mix = super::chords::mix;
        let rest = mix(since, self.running as u64);
        Some(((mix(bytes.0 ^ rest, sum(3)), mix(bytes.1 ^ rest, sum(4))), since))
    }

    /// The last mark's passage ends before byte `p`.
    fn end_mark(&mut self, w: &[u8], p: usize) {
        let t = &mut self.trace;
        if std::mem::take(&mut t.open) {
            let at = t.at.last().unwrap();
            let m = &mut t.run.marks[at.mark];
            (m.len, m.ticks, m.bytes) = (p - at.p, self.tick - at.tick, super::raw_key(&w[at.p..p]));
            m.counted.notes = (self.n - at.n) as u64;
            let tempos = &mut t.run.tempos;
            m.tempos = tempos.len() as u32..(tempos.len() + self.tempos.len() - at.tempos) as u32;
            tempos.extend(self.tempos[at.tempos..].iter().map(|&(tick, us)| (tick - at.tick, us)));
        }
    }

    /// The track is over: others may take over what is between its marks.
    fn end_trace(&mut self, w: &[u8], end: usize) {
        if !self.trace.run.marks.is_empty() {
            self.end_mark(w, end);
            self.out.dedup.repeats.add(&mut self.trace.run);
            self.begin_trace();
        }
    }

    /// The marks whose notes have all ended get their releases.
    fn fill(&mut self) {
        let t = &mut self.trace;
        while let Some(&Place { mark, p, tick, n, before, listed, .. }) = t.at.get(t.filled) {
            if self.closed < n || before > 0 && self.held_all > 0 {
                break;
            }
            let m = &mut t.run.marks[mark];
            let held = &mut t.run.held[m.held.start as usize..m.held.end as usize];
            let ticks = |t: u64| u32::try_from(t - tick).unwrap_or(u32::MAX);
            for (h, (slot, at)) in held.iter_mut().zip(self.releases.iter().skip(listed).take(before)) {
                *h = (slot, ticks(at));
            }
            for h in &mut held[before..] {
                h.1 = ticks(self.notes[(h.1 & self.mask) as usize].end);
            }
            t.filled += 1;
            // (what lasts longer than a number can say is not taken over)
            m.over = if held.iter().all(|h| h.1 != u32::MAX) { self.p - p } else { NEVER };
        }
    }

    /// Everything before a new mark (or a passage taken over) is written.
    fn pass(&mut self, new: bool) {
        self.out.flush();
        let (out, t) = (&mut self.out, &mut self.trace);
        let now = Counted { notes: 0, written: out.written, moments: out.moments, chords: out.chords, channels: out.channels, keys: out.keys };
        if std::mem::replace(&mut t.writing, new) {
            let was = t.counted;
            let m = &mut t.run.marks[t.at[t.passed - 1].mark];
            m.refs = put(&mut t.run.refs, &out.refs[t.refs..]);
            m.counted = Counted { notes: m.counted.notes, written: now.written - was.written, moments: now.moments - was.moments, chords: now.chords - was.chords, ..now };
        }
        t.passed += new as usize;
        (t.refs, t.counted) = (out.refs.len(), now);
        self.carry.0 |= std::mem::take(&mut out.channels);
        let keys = std::mem::take(&mut out.keys);
        self.carry.1 = [self.carry.1[0] | keys[0], self.carry.1[1] | keys[1]];
    }

    fn add_carry(&mut self) {
        self.out.channels |= self.carry.0;
        self.out.keys = [self.out.keys[0] | self.carry.1[0], self.out.keys[1] | self.carry.1[1]];
    }

    /// Go on behind a passage that was packed before. How many bytes it has.
    fn take_over(&mut self, w: &[u8], p: usize, run: &Run, which: Range<usize>) -> usize {
        let marks = &run.marks[which.clone()];
        self.end_mark(w, p);
        for &(slot, ticks) in part(&run.held, &marks[0].held) {
            let (slot, tick) = (slot as usize, self.tick + ticks as u64);
            if self.held[slot] > 0 {
                self.held[slot] -= 1;
                self.held_all -= 1;
                self.releases.push(slot as u16, tick);
                continue;
            }
            let note = &mut self.notes[(self.open[slot][0] & self.mask) as usize];
            (note.end, self.open[slot][0], note.next) = (tick, note.next, CLOSED);
        }
        // All notes have ended now, those since the last marks too: with what follows, up to there.
        self.p = p + marks[0].over;
        self.drain(true);
        self.pass(false);
        self.trace.run.take(run, which.clone());
        let (mut ticks, mut len) = (0, 0);
        for m in marks {
            let c = &m.counted;
            self.out.refs.extend_from_slice(part(&run.refs, &m.refs));
            self.out.written += c.written;
            self.out.moments += c.moments;
            self.out.chords += c.chords;
            self.taken += c.notes;
            self.carry.0 |= c.channels;
            self.carry.1 = [self.carry.1[0] | c.keys[0], self.carry.1[1] | c.keys[1]];
            let tick = self.tick + ticks;
            self.tempos.extend(part(&run.tempos, &m.tempos).iter().map(|&(t, us)| (tick + t, us)));
            ticks += m.ticks;
            len += m.len;
        }
        let next = &run.marks[which.end];
        self.tick += ticks;
        (self.running, self.out.tick) = (next.running, self.tick - next.since);
        for h in part(&run.held, &next.held) {
            self.held[h.0 as usize] += 1;
        }
        self.held_all = next.held.len() as u64;
        self.spots.clear();
        self.spots.push(Spot { tick: self.tick, first: self.n, what: 0 });
        self.spot = 0;
        len
    }

    /// Take in the events from `p` up to `end`, where one ends, or up to what is none. What is complete is written.
    fn read(&mut self, w: &[u8], mut p: usize, end: usize, after: usize) {
        while p < end {
            let to = (p + SLICE).min(end);
            // (an event has at least 3 bytes, or 2 behind which no note can be)
            while self.mask + 1 - (self.n - self.done) < SLICE as u32 / 3 + 8 {
                self.grow();
            }
            p = if self.held_all > 0 { self.walk::<true>(w, p, to, end, after) } else { self.walk::<false>(w, p, to, end, after) };
            self.p = p;
            self.drain(false);
            if std::mem::take(&mut self.marked) {
                p = self.mark(w, p, end);
            }
        }
    }

    fn grow(&mut self) {
        let (old, new) = (self.mask, self.mask * 2 + 1);
        let mut notes = vec![NO_NOTE; new as usize + 2];
        for i in self.done..self.n {
            notes[(i & new) as usize] = self.notes[(i & old) as usize];
        }
        (self.notes, self.mask) = (notes, new);
    }

    /// Take in the events that begin before `limit`; where the next one is (`end` if the track is damaged here:
    /// it is over). `end` is the end of the last one, or of the track. `HELD`: notes from before the piece may be held.
    fn walk<const HELD: bool>(&mut self, w: &[u8], mut p: usize, limit: usize, end: usize, after: usize) -> usize {
        assert!(limit <= end && end + BEHIND <= w.len());
        assert!(self.notes.len() == self.mask as usize + 2);
        let base = w.as_ptr();
        let (notes, mask) = (self.notes.as_mut_ptr(), self.mask);
        let open = self.open.as_mut_ptr() as *mut u32;
        let (mut n, mut tick, mut running) = (self.n, self.tick, self.running);
        // The CPU can't guess which notes are held when another is struck. So nothing depends on it:
        // what would be linked to no note is written behind the ring.
        let nowhere = mask as usize + 1;
        let mark_from = self.mark_from;
        // SAFETY (all of these): `slot` is below `SLOTS`, note numbers are masked to the ring, or `nowhere`.
        macro_rules! on {
            ($e:expr) => {{
                let e = $e;
                unsafe {
                    let open = open.add(2 * slot(e));
                    new_note(notes.add((n & mask) as usize), e >> 8);
                    let (first, last) = (*open, *open.add(1));
                    let none = first == NONE;
                    (*notes.add(std::hint::select_unpredictable(none, nowhere, (last & mask) as usize))).next = n;
                    *open = std::hint::select_unpredictable(none, n, first);
                    *open.add(1) = n;
                }
                n += 1;
            }};
        }
        macro_rules! off {
            ($e:expr) => {{
                let slot = slot($e);
                if HELD && self.held[slot] != 0 {
                    self.held[slot] -= 1;
                    self.held_all -= 1;
                    self.releases.push(slot as u16, tick);
                } else {
                    unsafe {
                        let first = open.add(2 * slot);
                        // (one with nothing open is ignored)
                        if *first != NONE {
                            let note = &mut *notes.add((*first & mask) as usize);
                            note.end = tick;
                            *first = note.next;
                            note.next = CLOSED;
                        }
                    }
                }
            }};
        }
        macro_rules! note {
            ($e:expr) => {{
                let e = $e;
                if is_on(e) { on!(e) } else { off!(e) }
            }};
        }
        macro_rules! wait {
            ($d:expr) => {{
                let d = $d;
                if d != 0 {
                    tick += d;
                    self.spots.push(Spot { tick, first: n, what: 0 });
                }
            }};
        }
        while p < limit {
            // SAFETY: p < end, and `BEHIND` more bytes can be read.
            let e = |k: usize| unsafe { (base.add(p + 4 * k) as *const u32).read_unaligned() };
            if p >= mark_from && w[p] != 0 && marks(e(0) as u64 | (e(1) as u64) << 32) {
                self.marked = true;
                break;
            }
            if unsafe { four_notes(base.add(p)) } && p + 16 <= limit {
                match unsafe { four_on(base.add(p)) } {
                    15 => { on!(e(0)); on!(e(1)); on!(e(2)); on!(e(3)); }
                    0 => { off!(e(0)); off!(e(1)); off!(e(2)); off!(e(3)); }
                    _ => { note!(e(0)); note!(e(1)); note!(e(2)); note!(e(3)); }
                }
                running = (e(3) >> 8) as u8;
                p += 16;
                continue;
            }
            let e = e(0);
            if one_note(e) && p + 4 <= end {
                wait!((e & 0x7F) as u64);
                running = (e >> 8) as u8;
                note!(e);
                p += 4;
                continue;
            }
            let Ok((delta, event, next)) = event(&w[..end], p, after, &mut running) else {
                (self.damaged, p) = (true, end);
                break;
            };
            wait!(delta);
            let what = match event {
                Event::Channel { status, d1, d2 } if status & 0xE0 == 0x80 => {
                    note!((status as u32) << 8 | (d1 as u32) << 16 | (d2 as u32) << 24);
                    0
                }
                Event::Channel { status, d1, d2 } => status as u32 | (d1 as u32) << 8 | (d2 as u32) << 16,
                Event::SysEx { status, at, len } => {
                    let to = &mut self.payloads;
                    to.list.push((status, to.bytes.len() as u32, len as u32));
                    to.bytes.extend_from_slice(&w[at..at + len]);
                    status as u32 | (to.list.len() as u32 - 1) << 8
                }
                Event::Tempo(us) => {
                    self.tempos.push((tick, us));
                    0
                }
                Event::Skipped => 0,
            };
            if what != 0 {
                self.spots.extend([Spot { tick, first: n, what }, Spot { tick, first: n, what: 0 }]);
            }
            p = next;
            if p > end + after {
                (self.damaged, p) = (true, end);
            }
        }
        (self.n, self.tick, self.running) = (n, tick, running);
        p
    }

    /// Everything before the first note still open is complete: write it. (`all`: the track is over,
    /// and notes still open are never released.)
    fn drain(&mut self, all: bool) {
        let mut closed = self.closed;
        while closed != self.n && self.notes[(closed & self.mask) as usize].next == CLOSED {
            closed += 1;
        }
        self.closed = closed;
        self.fill();
        if all {
            closed = self.n;
            self.closed = closed;
        }
        while let Some(&at) = self.spots.get(self.spot) {
            let to = match self.spots.get(self.spot + 1) {
                Some(next) => next.first,
                None if all => self.n,
                None => break,
            };
            if to > closed {
                break;
            }
            if at.what == MARK {
                // (the trace may be over)
                if self.trace.at.is_empty() { self.out.flush() } else { self.pass(true) }
            } else if at.what != 0 {
                self.other(at.tick, at.what);
            } else if to != at.first {
                self.group(at.tick, at.first, to);
                self.out.moment(at.tick, &mut self.chords);
            }
            self.done = to;
            self.spot += 1;
        }
        if self.spot > 1 << 14 || self.spot == self.spots.len() {
            self.spots.drain(..self.spot);
            self.spot = 0;
        }
        if self.spots.is_empty() {
            self.spots.push(Spot { tick: self.tick, first: self.n, what: 0 });
        }
    }

    fn other(&mut self, tick: u64, what: u32) {
        let status = what as u8;
        if status >= 0xF0 {
            let (_, at, len) = self.payloads.list[(what >> 8) as usize];
            self.out.other(tick, status, 0, 0, &self.payloads.bytes[at as usize..][..len as usize]);
        } else {
            self.out.other(tick, status, (what >> 8) as u8, (what >> 16) as u8, &[]);
        }
    }

    /// Put the notes `first..to`, all struck at `tick`, into `chords`.
    #[inline(never)]
    fn group(&mut self, tick: u64, first: u32, to: u32) {
        self.chords.clear();
        let mask = self.mask;
        if let Some(levels) = &self.levels {
            for i in first..to {
                let what = &mut self.notes[(i & mask) as usize].what;
                *what = *what & 0xFFFF | (levels[(*what >> 16 & 0x7F) as usize] as u32) << 16;
            }
        }
        let len = |n: &Note| if n.next == CLOSED { (n.end - tick).min(LONGEST) as u32 + 1 } else { 0 };
        if to - first == 1 {
            let n = self.notes[(first & mask) as usize];
            let id = id(&n, len(&n));
            return self.chords.push(Chord { copies: 1, keys: 1 << (n.what >> 8 & 127), ..shared(id) });
        }
        for i in first..to {
            let n = self.notes[(i & mask) as usize];
            let id = id(&n, len(&n));
            let mut g = self.table[self.place(id)] as usize;
            // SAFETY: `table` has only groups that exist, and 0.
            if unsafe { *self.ids.get_unchecked(g) } != id {
                g = self.find_group(id);
            }
            let key = (n.what >> 8 & 127) as usize;
            let count = unsafe { self.counts.get_unchecked_mut(g).0.get_unchecked_mut(key) };
            *count = count.wrapping_add(1);
            if *count == 0 {
                self.over.push((g as u32, key as u8));
            }
        }
        // By channel, length (never released comes last) and velocity.
        self.order.clear();
        for (g, &id) in self.ids[..self.groups].iter().enumerate().skip(1) {
            let len = (id >> 32) as u32;
            self.order.push(((id & 15 | id >> 11 & 16) << 39 | (len.wrapping_sub(1) as u64) << 7 | id >> 16 & 0x7F, g as u32));
        }
        if self.order.len() < 20 {
            for i in 1..self.order.len() {
                let mut j = i;
                while j > 0 && self.order[j - 1].0 > self.order[j].0 {
                    self.order.swap(j - 1, j);
                    j -= 1;
                }
            }
        } else {
            self.order.sort_unstable();
        }
        for i in 0..self.order.len() {
            self.take(self.order[i].1 as usize);
        }
        if self.groups > self.table.len() / 8 {
            self.table.fill(0);
        } else {
            for g in 1..self.groups {
                // (where it is found from, so whatever stood in its way goes, too)
                let mut at = self.place(self.ids[g]);
                while self.table[at] != 0 {
                    self.table[at] = 0;
                    at = (at + 1) & (self.table.len() - 1);
                }
            }
        }
        self.ids[1..self.groups].fill(u64::MAX);
        self.groups = 1;
    }

    /// Where `table` has a group, or behind there.
    #[inline(always)]
    fn place(&self, id: u64) -> usize {
        (id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & (self.table.len() - 1)
    }

    /// The group with this id that isn't where it should be: further on, or new.
    #[inline(never)]
    fn find_group(&mut self, id: u64) -> usize {
        let mut at = self.place(id);
        while self.table[at] != 0 {
            let g = self.table[at] as usize;
            if self.ids[g] == id {
                return g;
            }
            at = (at + 1) & (self.table.len() - 1);
        }
        let g = self.groups;
        self.groups += 1;
        if g == self.ids.len() {
            self.ids.resize(2 * g, u64::MAX);
            self.counts.resize(2 * g, Counts([0; 128]));
        }
        self.ids[g] = id;
        self.table[at] = g as u32;
        if self.groups * 2 > self.table.len() {
            self.table = vec![0; self.table.len() * 2];
            for g in 1..self.groups {
                let mut at = self.place(self.ids[g]);
                while self.table[at] != 0 {
                    at = (at + 1) & (self.table.len() - 1);
                }
                self.table[at] = g as u32;
            }
        }
        g
    }

    /// A group's counts become chords, one for each number of copies.
    #[inline]
    fn take(&mut self, g: usize) {
        let chord = shared(self.ids[g]);
        if !self.over.is_empty() {
            return self.take_many(g, chord);
        }
        let counts = &mut self.counts[g];
        let mut left = !keys_with(counts, 0);
        while left != 0 {
            let copies = counts.0[left.trailing_zeros() as usize];
            let keys = keys_with(counts, copies);
            self.chords.push(Chord { copies: copies as u32, keys, ..chord });
            left &= !keys;
        }
        counts.0 = [0; 128];
    }

    #[cold]
    #[inline(never)]
    fn take_many(&mut self, g: usize, chord: Chord) {
        let mut counts = self.counts[g].0.map(u32::from);
        self.over.retain(|&(of, key)| {
            counts[key as usize] += 256 * (of as usize == g) as u32;
            of as usize != g
        });
        self.counts[g].0 = [0; 128];
        for first in 0..128 {
            let copies = counts[first];
            if copies == 0 || counts[..first].contains(&copies) {
                continue;
            }
            let keys = (first..128).filter(|&k| counts[k] == copies).fold(0u128, |keys, k| keys | 1 << k);
            self.chords.push(Chord { copies, keys, ..chord });
        }
    }
}

/// What a note shares with the others of its chord: channel, whether its key is over 127, velocity and length.
#[inline(always)]
fn id(n: &Note, len: u32) -> u64 {
    (n.what & 0x7F_800F) as u64 | (len as u64) << 32
}

#[inline(always)]
fn shared(id: u64) -> Chord {
    Chord { slot: (id & 15 | id >> 11 & 16) as u8, vel: (id >> 16) as u8 & 0x7F, len: (id >> 32) as u32, copies: 0, keys: 0 }
}

/// The keys with this count.
#[inline(always)]
fn keys_with(counts: &Counts, count: u8) -> u128 {
    #[cfg(not(target_arch = "x86_64"))]
    return plain::keys_with(&counts.0, count);
    #[cfg(target_arch = "x86_64")]
    {
    let mut keys = 0u128;
    // SAFETY: `Counts` has 128 bytes and is aligned.
    unsafe {
        let (p, count) = (counts.0.as_ptr() as *const __m128i, _mm_set1_epi8(count as i8));
        for i in 0..8 {
            keys |= (_mm_movemask_epi8(_mm_cmpeq_epi8(_mm_load_si128(p.add(i)), count)) as u32 as u128) << (16 * i);
        }
    }
    keys
    }
}

// ------------------------------------------------------------------
// Pieces
// ------------------------------------------------------------------

/// How far behind a boundary its cut may be looked for, and how far behind the cut its piece may
/// go on to an event that waits.
pub(super) const TAIL: usize = 4 << 10;

/// The bytes behind a boundary that decide where its cut is.
pub(super) const LOOKAHEAD: usize = 2 * TAIL + 1024;

/// Where one piece should end and the next begin, guessed from the bytes there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Cut {
    pub at: usize,
    /// The running status there, if the event there needs it.
    pub running: Option<u8>,
    /// Nothing before it made sense (or it has only running status): `at` is just the boundary.
    pub blind: bool,
}

/// Does the event at `p` come at a later tick than the one before it? Pieces begin at such, so what is
/// struck together stays together.
fn waits(w: &[u8], p: usize) -> bool {
    w.get(p).is_none_or(|&b| b != 0)
}

/// Do 100 events in a row make sense from `p` on, the first with a status of its own?
fn plausible(w: &[u8], mut p: usize) -> bool {
    let mut running = 0;
    for n in 0..100 {
        if p + 16 > w.len() {
            return n > 20;
        }
        let before = p;
        let Ok((_, event, next)) = event(w, p, 0, &mut running) else { return false };
        if n == 0 && running == 0 || next > w.len() {
            return false;
        }
        // Data bytes have no upper bit, but for the keys of 256-key files.
        let data = match event {
            Event::Channel { status, .. } if status & 0xE0 == 0x80 => &w[next - 1..next],
            Event::Channel { status, .. } if status & 0xE0 == 0xC0 => &w[next - 1..next],
            Event::Channel { .. } => &w[next - 2..next],
            _ => &[],
        };
        if data.iter().any(|&b| b >= 0x80) || next == before {
            return false;
        }
        p = next;
    }
    true
}

/// The cut for the boundary before `w`, which has the next `LOOKAHEAD` bytes of the track (or what is left
/// of it). The same bytes always give the same cut.
pub(super) fn find_cut(w: &[u8]) -> Cut {
    let Some(guess) = (0..64.min(w.len())).find(|&p| plausible(w, p)) else { return Cut { at: 0, running: None, blind: true } };
    let (mut p, mut running) = (guess, 0);
    while p < guess + TAIL && !waits(w, p) {
        match event(w, p, 0, &mut running) {
            Ok((.., next)) if next <= w.len() => p = next,
            _ => break,
        }
    }
    let own = w[p.min(w.len())..].iter().skip_while(|&&b| b >= 0x80).nth(1).is_none_or(|&status| status >= 0x80);
    Cut { at: p, running: (!own).then_some(running), blind: false }
}

/// What a quick look at a piece finds.
pub(super) struct Look {
    /// Where its first event begins and its last one ends, from the piece's boundary on, and the running
    /// status assumed at the start, if that matters.
    pub from: usize,
    pub to: usize,
    pub assumed: Option<u8>,
    pub running: u8,
    /// Its length in ticks, and how far into it the last event is that becomes a moment.
    pub ticks: u64,
    pub last: Option<u64>,
    /// Releases of notes from before it, and notes still held at its end.
    pub need: [u32; SLOTS],
    pub left: [u32; SLOTS],
    /// It ends at a byte that is no event, or in the middle of one: if it began at the right place, the track is over.
    pub damaged: bool,
}

impl Default for Look {
    fn default() -> Self {
        Look { from: 0, to: 0, assumed: None, running: 0, ticks: 0, last: None, need: [0; SLOTS], left: [0; SLOTS], damaged: false }
    }
}

impl Look {
    /// Look through the events of `w[..have]` from `from` to the cut `to`. If no event begins right there, the cut
    /// was wrong: on to the first one behind it that waits. The track goes on for `after` bytes behind `have`.
    pub fn at(&mut self, w: &[u8], have: usize, after: usize, from: usize, running: u8, to: usize) {
        assert!(have + BEHIND <= w.len());
        (self.from, self.assumed, self.damaged) = (from, None, false);
        self.need.fill(0);
        self.left.fill(0);
        let (mut p, mut tick, mut last, mut running) = (from, 0u64, None, running);
        macro_rules! note {
            ($e:expr) => {{
                let (e, s) = ($e, slot($e));
                if is_on(e) {
                    self.left[s] += 1;
                    last = Some(tick);
                } else {
                    let none = (self.left[s] == 0) as u32;
                    self.need[s] += none;
                    self.left[s] -= 1 - none;
                }
            }};
        }
        let base = w.as_ptr();
        while p < to || (p > to && p > from && p < have && p < to + TAIL && !waits(w, p)) {
            // SAFETY: p < have, and `BEHIND` more bytes can be read.
            let e = |k: usize| unsafe { (base.add(p + 4 * k) as *const u32).read_unaligned() };
            if p + 16 <= to && unsafe { four_notes(base.add(p)) } {
                for k in 0..4 {
                    note!(e(k));
                }
                running = (e(3) >> 8) as u8;
                p += 16;
                continue;
            }
            let e = e(0);
            if one_note(e) && p + 4 <= have {
                running = (e >> 8) as u8;
                tick += (e & 0x7F) as u64;
                note!(e);
                p += 4;
                continue;
            }
            let Ok((delta, event, next)) = event(&w[..have], p, after, &mut running) else {
                self.damaged = true;
                break;
            };
            tick += delta;
            match event {
                Event::Channel { status, d1, d2 } if status & 0xE0 == 0x80 => note!((status as u32) << 8 | (d1 as u32) << 16 | (d2 as u32) << 24),
                Event::Channel { .. } | Event::SysEx { .. } => last = Some(tick),
                Event::Tempo(_) | Event::Skipped => {}
            }
            p = next;
            if p > have + after {
                (self.damaged, p) = (true, have + after);
                break;
            }
        }
        (self.to, self.running, self.ticks, self.last) = (p, running, tick, last);
    }
}

const OPEN: u64 = u64::MAX;

/// A note that waits: `Note::what`, and its end (or `OPEN`) in two halves.
type Held = [u32; 3];

/// The channel and key of such a note.
fn slot_of(note: &Held) -> u16 {
    ((note[0] & 15) << 8 | note[0] >> 8 & 0xFF) as u16
}

/// A place of a piece that can't be written yet: another event (`what`), so many chords, or so many notes
/// of which some are still open.
#[derive(Clone, Copy)]
struct Waiting {
    tick: u64,
    what: u32,
    chords: u32,
    notes: u32,
}

/// A piece from the first note on that is still open at its end.
pub(super) struct Parked<'a> {
    waiting: Vec<Waiting>,
    chords: Vec<Chord>,
    notes: Vec<Held>,
    /// Which of them are open.
    open: Vec<u32>,
    payloads: Payloads,
    /// Releases of notes from before the piece.
    pub releases: Releases,
    /// Releases found for its open notes since, in order.
    pub ends: Releases,
    pub tempos: Vec<(u64, u32)>,
    /// Its notes, and the tick it ends at.
    pub count: u64,
    pub tick: u64,
    out: Writer<'a>,
}

impl<'a> Parked<'a> {
    /// Give back what it has no use for: it may wait for long, and mostly holds far less than the largest before it.
    pub fn tighten(&mut self) {
        fn fit<T>(v: &mut Vec<T>) {
            if v.capacity() > v.len() + v.len() / 4 {
                v.shrink_to_fit();
            }
        }
        fit(&mut self.waiting);
        fit(&mut self.chords);
        fit(&mut self.notes);
        fit(&mut self.open);
    }

    pub fn new(dedup: &'a Dedup) -> Self {
        Parked {
            waiting: Vec::new(),
            chords: Vec::new(),
            notes: Vec::new(),
            open: Vec::new(),
            payloads: Payloads::default(),
            releases: Releases::default(),
            ends: Releases::default(),
            tempos: Vec::new(),
            count: 0,
            tick: 0,
            out: Writer::new(dedup),
        }
    }

    /// The channel and key of each open note, in order.
    pub fn open(&self) -> impl ExactSizeIterator<Item = u16> + '_ {
        self.open.iter().map(|&i| slot_of(&self.notes[i as usize]))
    }
}

impl<'a> Pairer<'a> {
    /// Pack the piece whose events are `w[from..to]`. What can't be written yet goes to `parked`, whatever that
    /// had before. The first chunk and the last one are loose, see `Writer::loose`.
    pub fn piece(&mut self, w: &[u8], from: usize, to: usize, after: usize, start: &Start, parked: &mut Parked<'a>) {
        self.held.copy_from_slice(&start.held);
        self.begin(start.tick, start.running, start.last);
        self.out.loose = true;
        self.read(w, from, to, after);
        let k = parked;
        (k.count, k.tick) = (self.n as u64, self.tick);
        k.waiting.clear();
        k.chords.clear();
        k.notes.clear();
        k.open.clear();
        k.ends.clear();
        std::mem::swap(&mut k.releases, &mut self.releases);
        std::mem::swap(&mut k.tempos, &mut self.tempos);
        std::mem::swap(&mut k.payloads, &mut self.payloads);
        for at in self.spot..self.spots.len() {
            let spot = self.spots[at];
            let to = self.spots.get(at + 1).map_or(self.n, |next| next.first);
            let item = Waiting { tick: spot.tick, what: spot.what, chords: 0, notes: 0 };
            if spot.what != 0 {
                k.waiting.push(item);
                continue;
            }
            if to == spot.first {
                continue;
            }
            let note = |i: u32| self.notes[(i & self.mask) as usize];
            if (spot.first..to).all(|i| note(i).next == CLOSED) {
                self.group(spot.tick, spot.first, to);
                k.waiting.push(Waiting { chords: self.chords.len() as u32, ..item });
                k.chords.extend_from_slice(&self.chords);
                continue;
            }
            for n in (spot.first..to).map(note) {
                if n.next != CLOSED {
                    k.open.push(k.notes.len() as u32);
                }
                let end = if n.next == CLOSED { n.end } else { OPEN };
                k.notes.push([n.what, end as u32, (end >> 32) as u32]);
            }
            k.waiting.push(Waiting { notes: to - spot.first, ..item });
        }
        std::mem::swap(&mut self.out, &mut k.out);
    }

    /// Write the rest of a piece whose open notes have their ends now. (Those that don't are never
    /// released.) It is in `out` then.
    pub fn finish(&mut self, k: &mut Parked<'a>) {
        std::mem::swap(&mut self.out, &mut k.out);
        std::mem::swap(&mut self.payloads, &mut k.payloads);
        // The oldest open note of a channel and key ends first.
        for slot in k.open() {
            self.open[slot as usize] = [NONE; 2];
        }
        self.next_open.clear();
        for (i, slot) in k.open().enumerate() {
            let [first, last] = &mut self.open[slot as usize];
            if *first == NONE { *first = i as u32 } else { self.next_open[*last as usize] = i as u32 }
            *last = i as u32;
            self.next_open.push(NONE);
        }
        for (slot, tick) in k.ends.iter() {
            let first = &mut self.open[slot as usize][0];
            let note = &mut k.notes[k.open[*first as usize] as usize];
            (note[1], note[2]) = (tick as u32, (tick >> 32) as u32);
            *first = self.next_open[*first as usize];
        }
        let (mut chords, mut notes) = (&k.chords[..], &k.notes[..]);
        (self.n, self.done) = (0, 0);
        for i in &k.waiting {
            if i.what != 0 {
                self.other(i.tick, i.what);
                continue;
            }
            if i.notes == 0 {
                self.chords.clear();
                self.chords.extend_from_slice(chords.split_off(..i.chords as usize).unwrap());
            } else {
                while self.mask < i.notes {
                    self.grow();
                }
                for (to, &[what, low, high]) in self.notes.iter_mut().zip(notes.split_off(..i.notes as usize).unwrap()) {
                    let end = low as u64 | (high as u64) << 32;
                    *to = Note { what, next: if end == OPEN { NONE } else { CLOSED }, end };
                }
                self.group(i.tick, 0, i.notes);
            }
            self.out.moment(i.tick, &mut self.chords);
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[test]
fn plain_code_finds_what_sse_finds() {
    // Bytes around the limits of what is a note, in every place of a group.
    let edge = [0u8, 1, 0x7F, 0x80, 0x8F, 0x90, 0x9F, 0xA0, 0xFF];
    let mut x = 1u32;
    let mut next = |n: usize| {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 16) as usize % n
    };
    let mut all = 0;
    for _ in 0..200_000 {
        let mut b = [0u8; 16];
        for g in b.chunks_mut(4) {
            g.copy_from_slice(&[0, 0x80 + next(32) as u8, next(128) as u8, edge[next(3)]]);
        }
        if next(2) == 0 {
            b[next(16)] = edge[next(9)];
        }
        // SAFETY: 16 bytes are there.
        unsafe {
            assert_eq!(four_notes(b.as_ptr()), plain::four_notes(b.as_ptr()), "{b:x?}");
            assert_eq!(four_on(b.as_ptr()), plain::four_on(b.as_ptr()), "{b:x?}");
            all += four_notes(b.as_ptr()) as u32;
        }
        let mut counts = Counts([0; 128]);
        counts.0.iter_mut().for_each(|c| *c = next(3) as u8);
        assert_eq!(keys_with(&counts, 2), plain::keys_with(&counts.0, 2));
    }
    assert!((50_000..190_000).contains(&all), "{all}");
}
