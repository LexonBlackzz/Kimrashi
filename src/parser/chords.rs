//! How a song's notes are stored: as chords.
//!
//! A track is a list of chunks, and equal chunks are stored once: black MIDIs repeat themselves a
//! lot. A chunk is a row of moments: the ticks since the last one, then the chords struck there,
//! or one other event.
//!
//!   moment = wait, then chords or one other event
//!   chord  = channel << 4 | kind << 1 | whether another chord follows, then by kind
//!            0  nothing: the keys of its model
//!            1  a key
//!            2  a row of keys: the first, how many
//!            3  a few keys: how many, each key
//!            4  several rows: how many, the first key and the count of each
//!            5  a bitmap: first byte << 4 | last byte, then the bytes
//!            7  flags, what is new, and then a chord again. Flags: 1 velocity, 2 length,
//!               4 copies, which are in the upper five bits, or follow if those are 31. No
//!               flags: the keys are 128 higher.
//!   other  = 0x0C, status, data (SysEx: how long it is, then its payload)
//!
//! Waits, lengths, big copies and SysEx lengths are numbers as in a MIDI file, 7 bits a byte.
//! A length is stored plus one, 0 is a note that is never released. Copies is how often each key
//! is struck at once.
//!
//! What a chord doesn't say it has from its model: the chord at the same place in the moment
//! before, counted within its channel, or else the channel's last one. Nothing refers to an
//! earlier chunk, so reading can start at any.
//!
//! The chords of a moment are in the order of channel, length, velocity and lowest key, and a chunk
//! ends where a hash of its moments says so. So the same music becomes the same chunks wherever
//! it is.

use super::{get_vlv, Record};
use std::sync::Mutex;

/// Notes of a track that are struck at once and share all but their keys.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Chord {
    /// The channel, 16 higher if the keys are.
    pub(super) slot: u8,
    pub vel: u8,
    /// How long they are, plus 1. 0: never released.
    pub len: u32,
    /// How often each key is struck.
    pub copies: u32,
    /// A bit for each key.
    pub(super) keys: u128,
}

impl Chord {
    /// What a chord's model is when there is none: nothing about it fits.
    const NONE: Chord = Chord { slot: 0, vel: 0xFF, len: u32::MAX, copies: 0, keys: 0 };

    #[inline]
    pub fn ch(&self) -> u8 {
        self.slot & 15
    }

    pub fn dur(&self) -> Option<u32> {
        self.len.checked_sub(1)
    }

    /// Write its keys to `to`, from the lowest on; how many there are. (Quicker than `keys`.)
    #[inline(always)]
    pub fn write_keys(&self, to: &mut [u8; 128]) -> usize {
        let high = self.slot >> 4 << 7;
        let mut n = 0;
        for (mut left, base) in [(self.keys as u64, high), ((self.keys >> 64) as u64, high | 64)] {
            while left != 0 {
                to[n & 127] = base | left.trailing_zeros() as u8;
                left &= left - 1;
                n += 1;
            }
        }
        n
    }

    /// Its keys, from the lowest on.
    #[inline]
    pub fn keys(&self) -> impl Iterator<Item = u8> {
        let (high, mut half) = (self.slot >> 4 << 7, 0);
        let mut left = [self.keys as u64, (self.keys >> 64) as u64];
        std::iter::from_fn(move || {
            if left[half] == 0 {
                half += 1;
                if half > 1 || left[1] == 0 {
                    half = 1;
                    return None;
                }
            }
            let key = left[half].trailing_zeros() as u8;
            left[half] &= left[half] - 1;
            Some(high | (half as u8) << 6 | key)
        })
    }

    /// How many notes it is.
    #[inline]
    pub fn notes(&self) -> u64 {
        self.keys.count_ones() as u64 * self.copies as u64
    }
}

/// What a track has at one place.
#[derive(Clone, Copy, Debug)]
pub enum Moment<'a> {
    Chords(&'a [Chord]),
    Other(Record),
}

/// A packed track: its chunks, in order (see `MidiFile::track`).
#[derive(Clone, Copy)]
pub struct Track<'a> {
    pub(super) refs: &'a [u32],
    pub(super) chunks: &'a [Chunk],
    pub(super) store: &'a [u8],
}

/// A distinct chunk's place in `MidiFile::store`.
#[derive(Clone, Copy, Debug)]
pub struct Chunk {
    pub(super) start: u64,
    pub(super) len: u32,
}

/// Readable bytes behind the last chunk in the store.
pub(super) const PADDING: usize = 16;

/// A place in a track, between two moments. The default is its start.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Place {
    /// The chunk to read next (index into the track's list), and where in it.
    chunk: u32,
    at: u32,
    /// The tick of the last moment before it.
    tick: u64,
}

impl Place {
    /// The tick of the next moment.
    #[inline]
    pub fn next_tick(&self, t: Track) -> Option<u64> {
        let c = t.chunks[*t.refs.get(self.chunk as usize)? as usize];
        Some(self.tick.wrapping_add(get_vlv(t.store, c.start as usize + self.at as usize).0))
    }
}

/// Reads tracks on from any `Place`: from where it read last at once, else from the start of the
/// chunk the place is in (less than a microsecond).
///
/// A song can have 60,000 tracks with a reader each, of which a page takes a few notes. So what most tracks
/// need, those with single chords on one channel, is in one cache line.
#[derive(Clone)]
pub struct ChordReader {
    /// The last chord in the chunk of the first slot there. (`Chord::NONE` before it: that has no copies.)
    first: Chord,
    /// Where it stands: the distinct chunk, and the place in it.
    chunk: u32,
    at: u32,
    /// There were several chords in the last moment: `Rest::now`.
    several: bool,
    rest: Option<Box<Rest>>,
}

#[derive(Clone, Default)]
struct Rest {
    /// The last chord of each other slot that has one, and where in `last` that is, plus 1.
    last: Vec<Chord>,
    index: [u8; 32],
    /// The last moment's chords, and those before (only used while reading).
    now: Vec<Chord>,
    before: Vec<Chord>,
}

impl Default for ChordReader {
    fn default() -> Self {
        ChordReader { first: Chord::NONE, chunk: u32::MAX, at: 0, several: false, rest: None }
    }
}

/// `n` keys from `first` on.
#[inline]
fn row(first: u8, n: u8) -> u128 {
    (u128::MAX >> (128 - n as u32)) << first
}

/// The first byte that says what kind of chord there is at `p`, its slot, and what is behind it.
#[inline(always)]
fn head_at(b: &[u8], p: usize) -> (u8, u8, usize) {
    let head = b[p];
    if head & 0x0E == 0x0E && b[p + 1] == 0 {
        return (b[p + 2], head >> 4 | 16, p + 3);
    }
    (head, head >> 4, p + 1)
}

/// The model of a moment's next chord among those of the moment before, of which `q` were passed.
#[inline(always)]
fn model<'m>(before: &'m [Chord], q: &mut usize, slot: u8) -> Option<&'m Chord> {
    while *q < before.len() && before[*q].slot < slot {
        *q += 1;
    }
    let m = before.get(*q).filter(|m| m.slot == slot)?;
    *q += 1;
    Some(m)
}

/// The chord that `head` and the bytes from `p` on make of its model, whether another one follows, and where.
/// (Field by field: copying a chord whole that was just written in parts makes the CPU wait.)
#[inline(always)]
fn chord_like(model: &Chord, slot: u8, mut head: u8, b: &[u8], mut p: usize) -> (Chord, bool, usize) {
    let (mut vel, mut len, mut copies) = (model.vel, model.len, model.copies);
    if head & 0x0E == 0x0E {
        let flags = b[p];
        p += 1;
        if flags & 1 != 0 {
            vel = b[p];
            p += 1;
        }
        if flags & 2 != 0 {
            let (new, after) = get_vlv(b, p);
            (len, p) = (new as u32, after);
        }
        if flags & 4 != 0 {
            copies = (flags >> 3) as u32;
            if copies == 31 {
                let (new, after) = get_vlv(b, p);
                (copies, p) = (new as u32, after);
            }
        }
        head = b[p];
        p += 1;
    }
    let keys = match head >> 1 & 7 {
        0 => model.keys,
        1 => {
            p += 1;
            let key = b[p - 1];
            let one = 1u64 << (key & 63);
            if key & 64 == 0 { one as u128 } else { (one as u128) << 64 }
        }
        2 => {
            p += 2;
            row(b[p - 2], b[p - 1])
        }
        3 => {
            let keys = &b[p + 1..][..b[p] as usize];
            let mut half = [0u64; 2];
            for &k in keys {
                half[(k >> 6 & 1) as usize] |= 1 << (k & 63);
            }
            p += 1 + keys.len();
            half[0] as u128 | (half[1] as u128) << 64
        }
        4 => {
            let rows = &b[p + 1..][..2 * b[p] as usize];
            p += 1 + rows.len();
            rows.chunks_exact(2).fold(0, |keys, r| keys | row(r[0], r[1]))
        }
        _ => {
            let (from, to) = ((b[p] >> 4) as u32, (b[p] & 15) as u32);
            let bits = u128::from_le_bytes(b[p + 1..][..16].try_into().unwrap());
            p += 2 + (to - from) as usize;
            (bits & u128::MAX >> (120 - 8 * (to - from))) << (8 * from)
        }
    };
    (Chord { slot, vel, len, copies, keys }, head & 1 != 0, p)
}

/// The event that isn't a chord at `p` of `b`, which is at `start` in the store, and where it ends.
#[inline]
fn other(b: &[u8], mut p: usize, start: usize) -> (Record, usize) {
    let status = b[p];
    p += 1;
    let rec = match status & 0xF0 {
        0xC0 | 0xD0 => {
            p += 1;
            Record::Other { status, d1: b[p - 1], d2: 0 }
        }
        0xF0 => {
            let (len, at) = get_vlv(b, p);
            p = at + len as usize;
            Record::Sysex { status, at: start + at, len: len as u32 }
        }
        _ => {
            p += 2;
            Record::Other { status, d1: b[p - 2], d2: b[p - 1] }
        }
    };
    (rec, p)
}

/// What `ChordReader::moment` read.
#[derive(Clone, Copy)]
enum Got {
    /// One chord: the last of this slot.
    One(u8),
    /// The chords in `Rest::now`.
    Several,
    Other(Record),
}

impl ChordReader {
    /// Read on from `place` up to `end` (not including it), or until `f` returns false. It gets each moment and its
    /// tick; `place` is behind the last one then.
    #[inline]
    pub fn read_to(&mut self, t: Track, place: &mut Place, end: u64, mut f: impl FnMut(u64, Moment) -> bool) {
        while let Some(&id) = t.refs.get(place.chunk as usize) {
            if place.at == 0 {
                t.fetch(place.chunk as usize);
            }
            let c = t.chunks[id as usize];
            let (start, len) = (c.start as usize, c.len as usize);
            let b = &t.store[start..start + len + PADDING];
            let (wait, mut p) = get_vlv(b, place.at as usize);
            let mut tick = place.tick.wrapping_add(wait);
            if tick >= end {
                return;
            }
            self.stand(id, b, place.at);
            loop {
                let (got, at) = self.moment(b, p, start);
                let go_on = f(tick, self.show(got));
                if go_on && at < len {
                    let (wait, after) = get_vlv(b, at);
                    let next = tick.wrapping_add(wait);
                    if next < end {
                        (tick, p) = (next, after);
                        continue;
                    }
                }
                self.at = at as u32;
                (place.at, place.tick) = (at as u32, tick);
                if at < len {
                    return;
                }
                (place.chunk, place.at) = (place.chunk + 1, 0);
                if !go_on {
                    return;
                }
                break;
            }
        }
    }

    /// The next moment and its tick, if that is before `end`.
    #[inline]
    pub fn next(&mut self, t: Track, place: &mut Place, end: u64) -> Option<(u64, Moment<'_>)> {
        let &id = t.refs.get(place.chunk as usize)?;
        let c = t.chunks[id as usize];
        let (start, len) = (c.start as usize, c.len as usize);
        let b = &t.store[start..start + len + PADDING];
        let (wait, p) = get_vlv(b, place.at as usize);
        let tick = place.tick.wrapping_add(wait);
        if tick >= end {
            return None;
        }
        self.stand(id, b, place.at);
        let (got, at) = self.moment(b, p, start);
        self.at = at as u32;
        *place = if at == len { Place { chunk: place.chunk + 1, at: 0, tick } } else { Place { at: at as u32, tick, ..*place } };
        Some((tick, self.show(got)))
    }

    /// Be at place `at` of chunk `id`, whose bytes are `b`.
    #[inline]
    fn stand(&mut self, id: u32, b: &[u8], at: u32) {
        if self.chunk != id || self.at != at {
            (self.first, self.chunk, self.at, self.several) = (Chord::NONE, id, 0, false);
            if let Some(rest) = &mut self.rest {
                rest.index = [0; 32];
                rest.last.clear();
            }
            while self.at < at {
                let (_, p) = get_vlv(b, self.at as usize);
                self.at = self.moment(b, p, 0).1 as u32;
            }
        }
    }

    /// The last chord of a slot.
    #[inline(always)]
    fn last_of(&self, slot: u8) -> &Chord {
        if self.first.slot == slot {
            return &self.first;
        }
        match &self.rest {
            Some(rest) if rest.index[slot as usize & 31] != 0 => &rest.last[rest.index[slot as usize & 31] as usize - 1],
            _ => &Chord::NONE,
        }
    }

    /// `c` is its slot's last chord now.
    #[inline(always)]
    fn set_last(&mut self, c: Chord) {
        if self.first.slot == c.slot || self.first.copies == 0 {
            self.first = c;
            return;
        }
        let rest = self.rest.get_or_insert_default();
        let index = &mut rest.index[c.slot as usize & 31];
        if *index == 0 {
            rest.last.push(c);
            *index = rest.last.len() as u8;
        } else {
            rest.last[*index as usize - 1] = c;
        }
    }

    #[inline(always)]
    fn show(&self, got: Got) -> Moment<'_> {
        match got {
            Got::One(slot) => Moment::Chords(std::slice::from_ref(self.last_of(slot))),
            Got::Several => Moment::Chords(self.rest.as_ref().map_or(&[], |r| &r.now)),
            Got::Other(rec) => Moment::Other(rec),
        }
    }

    /// Read what comes after a moment's wait, at `p`, and where it ends. `start` is where `b` is in the store.
    #[inline(always)]
    fn moment(&mut self, b: &[u8], p: usize, start: usize) -> (Got, usize) {
        let head = b[p];
        if head & 0x0E == 0x0C {
            let (rec, p) = other(b, p + 1, start);
            return (Got::Other(rec), p);
        }
        // Most moments of most songs are one chord behind another single one. Then its model is its
        // slot's last, and no list is needed.
        let (head, slot, p) = head_at(b, p);
        let mut q = 0;
        let among = match &self.rest {
            Some(rest) if self.several => model(&rest.now, &mut q, slot),
            _ => None,
        };
        let (c, more, p) = chord_like(among.unwrap_or(self.last_of(slot)), slot, head, b, p);
        self.set_last(c);
        if !more {
            self.several = false;
            return (Got::One(slot), p);
        }
        (Got::Several, self.others(c, q, b, p))
    }

    /// The other chords of a moment that began with `first`, into `now`; `q` of those before were models.
    #[inline]
    fn others(&mut self, first: Chord, mut q: usize, b: &[u8], mut p: usize) -> usize {
        // (Taken out of the box meanwhile.)
        let rest = self.rest.get_or_insert_default();
        let (mut now, before) = (std::mem::take(&mut rest.before), std::mem::take(&mut rest.now));
        let models = if self.several { &before[..] } else { &[] };
        now.clear();
        now.push(first);
        loop {
            let (head, slot, after) = head_at(b, p);
            let model = model(models, &mut q, slot).unwrap_or(self.last_of(slot));
            let (c, more, after) = chord_like(model, slot, head, b, after);
            now.push(c);
            self.set_last(c);
            p = after;
            if !more {
                break;
            }
        }
        self.several = true;
        let rest = self.rest.get_or_insert_default();
        (rest.now, rest.before) = (now, before);
        p
    }
}

/// A track's records one by one (see `Track::records`).
pub struct Records<'a> {
    track: Track<'a>,
    place: Place,
    reader: ChordReader,
    tick: u64,
    /// The records of the last moment, the next one last.
    left: Vec<Record>,
}

impl<'a> Track<'a> {
    /// Have the CPU fetch the chunks behind number `at`: each is somewhere else in memory, and would be
    /// waited for.
    #[inline]
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_variables))]
    fn fetch(self, at: usize) {
        // (elsewhere the CPU is left to it)
        #[cfg(target_arch = "x86_64")]
        use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
        #[cfg(target_arch = "x86_64")]
        // SAFETY: fetching ahead reads nothing, wherever it is.
        unsafe {
            if let Some(&id) = self.refs.get(at + 4) {
                _mm_prefetch(self.chunks.as_ptr().wrapping_add(id as usize) as *const i8, _MM_HINT_T0);
            }
            if let Some(&id) = self.refs.get(at + 2) {
                let c = self.chunks[id as usize];
                for line in 0..(c.len as usize).div_ceil(64).min(16) {
                    _mm_prefetch(self.store.as_ptr().wrapping_add(c.start as usize + line * 64) as *const i8, _MM_HINT_T0);
                }
            }
        }
    }

    /// All of its records with their ticks, every note on its own. (Whoever is in a hurry reads
    /// the chords, with a `ChordReader`.)
    pub fn records(self) -> Records<'a> {
        self.records_from(Place::default())
    }

    pub fn records_from(self, place: Place) -> Records<'a> {
        Records { track: self, place, reader: ChordReader::default(), tick: 0, left: Vec::new() }
    }
}

impl Iterator for Records<'_> {
    type Item = (u64, Record);

    fn next(&mut self) -> Option<(u64, Record)> {
        while self.left.is_empty() {
            let (tick, moment) = self.reader.next(self.track, &mut self.place, u64::MAX)?;
            self.tick = tick;
            match moment {
                Moment::Other(rec) => self.left.push(rec),
                Moment::Chords(chords) => {
                    for c in chords {
                        for _ in 0..c.copies {
                            self.left.extend(c.keys().map(|key| Record::Note { ch: c.ch(), key, vel: c.vel, dur: c.dur() }));
                        }
                    }
                    self.left.reverse();
                }
            }
        }
        Some((self.tick, self.left.pop()?))
    }
}

// ------------------------------------------------------------------
// Writing
// ------------------------------------------------------------------

/// Two numbers to one, well mixed.
#[inline(always)]
pub(super) fn mix(a: u64, b: u64) -> u64 {
    let m = (a ^ 0x9E37_79B9_7F4A_7C15) as u128 * (b ^ 0xD6E8_FEB8_6659_FD93) as u128;
    m as u64 ^ (m >> 64) as u64
}

/// How big chunks are on average.
const CHUNK: u64 = 512;

/// What a chunk's key starts from.
const NO_KEY: (u64, u64) = (1, 2);

/// Writes a track's moments and cuts them into chunks as it goes.
pub(super) struct Writer<'a> {
    pub dedup: &'a Dedup,
    /// The chunk being written, in `data[..at]`, and its key so far.
    data: Vec<u8>,
    at: usize,
    key: (u64, u64),
    /// It ends with the last moment, unless a cut turns out to be inside that one (see `rewrite`).
    due: bool,
    /// As in `ChordReader`.
    last: [Chord; 32],
    seen: u32,
    before: Vec<Chord>,
    /// The tick of the last moment written.
    pub tick: u64,
    /// The first chunk is a piece's, which began at a cut and not where a chunk would: it goes to `head`,
    /// to be written again with what comes before it (see `rewrite`).
    pub loose: bool,
    pub head: Vec<u8>,
    /// The finished chunks (ids from `Dedup::insert`), and their bytes, equal ones counted again.
    pub refs: Vec<u32>,
    pub written: u64,
    /// How many moments and chords there were, the channels with notes, and all keys (0-127, and the higher ones).
    pub moments: u64,
    pub chords: u64,
    pub channels: u16,
    pub keys: [u128; 2],
}

impl<'a> Writer<'a> {
    pub fn new(dedup: &'a Dedup) -> Self {
        Writer {
            dedup,
            data: Vec::new(),
            at: 0,
            key: NO_KEY,
            due: false,
            last: [Chord::NONE; 32],
            seen: 0,
            before: Vec::new(),
            tick: 0,
            loose: false,
            head: Vec::new(),
            refs: Vec::new(),
            written: 0,
            moments: 0,
            chords: 0,
            channels: 0,
            keys: [0; 2],
        }
    }

    #[inline]
    fn room(&mut self, n: usize) {
        if self.data.len() < self.at + n {
            self.data.resize((self.at + n) * 2, 0);
        }
    }

    #[inline]
    fn byte(&mut self, b: u8) {
        self.data[self.at] = b;
        self.at += 1;
    }

    #[inline]
    fn number(&mut self, v: u64) {
        if v < 0x80 {
            return self.byte(v as u8);
        }
        let bytes = (64 - v.leading_zeros()).div_ceil(7);
        for i in (0..bytes).rev() {
            self.byte((v >> (7 * i)) as u8 & 0x7F | ((i > 0) as u8) << 7);
        }
    }

    /// The chords struck at `tick`, in their order (`Pairer::group` gives them so). They are left in no particular state.
    pub fn moment(&mut self, tick: u64, chords: &mut Vec<Chord>) {
        if self.due {
            self.flush();
        }
        self.moments += 1;
        self.chords += chords.len() as u64;
        // (a chord takes 40 bytes at most)
        self.room(16 + chords.len() * 48);
        let wait = tick - self.tick;
        self.tick = tick;
        // (Then it may be the second half of a moment, and says nothing.)
        let half = self.loose && self.at == 0 && wait == 0;
        let mut hash = mix(wait, 5);
        self.number(wait);
        let mut q = 0;
        for (i, c) in chords.iter().enumerate() {
            hash = mix(hash ^ c.keys as u64, (c.keys >> 64) as u64 ^ (c.slot as u64) << 56 ^ (c.vel as u64) << 48 ^ (c.copies as u64) << 32 ^ c.len as u64);
            self.channels |= 1 << c.ch();
            self.keys[(c.slot >> 4) as usize] |= c.keys;
            while q < self.before.len() && self.before[q].slot < c.slot {
                q += 1;
            }
            let model = match self.before.get(q) {
                Some(m) if m.slot == c.slot => {
                    q += 1;
                    *m
                }
                _ if self.seen >> c.slot & 1 != 0 => self.last[c.slot as usize],
                _ => Chord::NONE,
            };
            let head = c.ch() << 4 | (i + 1 < chords.len()) as u8;
            if c.slot >= 16 {
                self.byte(head | 0x0E);
                self.byte(0);
            }
            let (vel, len, copies) = (c.vel != model.vel, c.len != model.len, c.copies != model.copies);
            if vel | len | copies {
                self.byte(head | 0x0E);
                self.byte(vel as u8 | (len as u8) << 1 | (copies as u8) << 2 | (c.copies.min(31) as u8) << 3);
                if vel {
                    self.byte(c.vel);
                }
                if len {
                    self.number(c.len as u64);
                }
                if copies && c.copies >= 31 {
                    self.number(c.copies as u64);
                }
            }
            if c.keys == model.keys {
                self.byte(head);
            } else {
                self.keys(head, c.keys);
            }
            self.last[c.slot as usize] = *c;
            self.seen |= 1 << c.slot;
        }
        let weight = 1 + 5 * chords.len() as u64;
        std::mem::swap(&mut self.before, chords);
        self.end_moment(hash, weight);
        self.due &= !half;
    }

    /// Keys in whichever way is shortest.
    #[inline]
    fn keys(&mut self, head: u8, keys: u128) {
        let n = keys.count_ones() as usize;
        let first = keys.trailing_zeros() as u8;
        if n == 1 {
            self.byte(head | 1 << 1);
            return self.byte(first);
        }
        let rows = (keys & !(keys << 1)).count_ones() as usize;
        if rows == 1 {
            self.byte(head | 2 << 1);
            self.byte(first);
            return self.byte(n as u8);
        }
        let (from, to) = (first / 8, (127 - keys.leading_zeros() as u8) / 8);
        let bitmap = 2 + (to - from) as usize;
        let mut left = keys;
        if 1 + n <= bitmap.min(1 + 2 * rows) {
            self.byte(head | 3 << 1);
            self.byte(n as u8);
            while left != 0 {
                self.byte(left.trailing_zeros() as u8);
                left &= left - 1;
            }
        } else if 1 + 2 * rows < bitmap {
            self.byte(head | 4 << 1);
            self.byte(rows as u8);
            while left != 0 {
                let from = left.trailing_zeros();
                let n = (left >> from).trailing_ones();
                self.byte(from as u8);
                self.byte(n as u8);
                left &= !row(from as u8, n as u8);
            }
        } else {
            self.byte(head | 5 << 1);
            self.byte(from << 4 | to);
            self.data[self.at..self.at + 16].copy_from_slice(&(keys >> (from * 8)).to_le_bytes());
            self.at += bitmap - 1;
        }
    }

    /// Another event at `tick`: a controller or the like, or a SysEx with its payload.
    pub fn other(&mut self, tick: u64, status: u8, d1: u8, d2: u8, payload: &[u8]) {
        if self.due {
            self.flush();
        }
        self.room(32 + payload.len());
        let wait = tick - self.tick;
        self.tick = tick;
        self.number(wait);
        self.byte(6 << 1);
        self.byte(status);
        let mut hash = mix(wait, status as u64 | (d1 as u64) << 8 | (d2 as u64) << 16 | (payload.len() as u64) << 24);
        match status & 0xF0 {
            0xC0 | 0xD0 => self.byte(d1),
            0xF0 => {
                self.number(payload.len() as u64);
                self.data[self.at..self.at + payload.len()].copy_from_slice(payload);
                self.at += payload.len();
                for part in payload.chunks(8) {
                    hash = mix(hash, part.iter().fold(0, |v, &b| v << 8 | b as u64));
                }
            }
            _ => {
                self.byte(d1);
                self.byte(d2);
            }
        }
        self.end_moment(hash, 5);
    }

    /// Whether the chunk is to end with the moment just written. The more there was in it (`weight`), the likelier that is.
    #[inline]
    fn end_moment(&mut self, hash: u64, weight: u64) {
        self.key = (mix(self.key.0, hash), mix(hash, self.key.1.rotate_left(23)));
        let len = self.at as u64;
        let mut chance = (u64::MAX / CHUNK).saturating_mul(weight);
        if len > CHUNK * 2 {
            chance = chance.saturating_mul(1 + (len - CHUNK * 2) / 16);
        }
        self.due = len >= CHUNK / 4 && mix(hash, 77) <= chance;
    }

    /// End the chunk here, if there is one.
    pub fn flush(&mut self) {
        if self.at > 0 {
            if self.loose {
                self.loose = false;
                self.head = self.take_rest();
                return;
            }
            self.written += self.at as u64;
            self.refs.push(self.dedup.insert(self.key, &self.data[..self.at]));
            self.begin_chunk();
        }
    }

    fn begin_chunk(&mut self) {
        (self.at, self.key, self.seen, self.due) = (0, NO_KEY, 0, false);
        self.before.clear();
    }

    /// The chunk being written, unfinished.
    pub fn take_rest(&mut self) -> Vec<u8> {
        let rest = self.data[..self.at].to_vec();
        self.begin_chunk();
        rest
    }

    /// Write loose parts of chunks again, one after another. (Then `refs` are only theirs.) If the cut between
    /// two is inside a tick, what was struck there becomes one moment again: halves would match nothing.
    pub fn rewrite(&mut self, parts: &[Vec<u8>]) {
        self.start(0);
        // The last chords and their tick, which aren't written before it is clear that no more belong to them.
        let (mut last, mut tick) = (Vec::new(), 0);
        for part in parts {
            let b = &[&part[..], &[0; PADDING]].concat()[..];
            let mut reader = ChordReader::default();
            let mut at = 0;
            while at < part.len() {
                let begins = at == 0;
                let (wait, p) = get_vlv(b, at);
                let got;
                (got, at) = reader.moment(b, p, 0);
                let moment = reader.show(got);
                if let (true, 0, false, Moment::Chords(chords)) = (begins, wait, last.is_empty(), moment) {
                    together(&mut last, chords);
                    continue;
                }
                if !last.is_empty() {
                    self.moment(tick, &mut last);
                    last.clear();
                }
                tick += wait;
                match moment {
                    Moment::Chords(chords) => last.extend_from_slice(chords),
                    Moment::Other(Record::Sysex { status, at, len }) => self.other(tick, status, 0, 0, &b[at..at + len as usize]),
                    Moment::Other(Record::Other { status, d1, d2 }) => self.other(tick, status, d1, d2, &[]),
                    Moment::Other(Record::Note { .. }) => unreachable!("notes come as chords"),
                }
            }
        }
        if !last.is_empty() {
            self.moment(tick, &mut last);
        }
        self.flush();
    }

    /// Begin another track.
    pub fn start(&mut self, tick: u64) {
        debug_assert!(self.at == 0);
        self.tick = tick;
        self.loose = false;
        self.head.clear();
        self.refs.clear();
        (self.written, self.moments, self.chords, self.channels, self.keys) = (0, 0, 0, 0, [0; 2]);
    }
}

/// Add chords struck at the same tick to `chords`, as if they had been found together (see `Pairer::group`).
fn together(chords: &mut Vec<Chord>, more: &[Chord]) {
    // How often each key is struck, by all else, in the order of the chords.
    let mut groups = std::collections::BTreeMap::<(u8, u32, u8), [u32; 128]>::new();
    for c in chords.iter().chain(more) {
        let counts = groups.entry((c.slot, c.len.wrapping_sub(1), c.vel)).or_insert([0; 128]);
        for key in c.keys() {
            counts[key as usize & 127] += c.copies;
        }
    }
    chords.clear();
    for ((slot, len, vel), mut counts) in groups {
        while let Some(&copies) = counts.iter().find(|&&n| n > 0) {
            let mut keys = 0;
            for (key, n) in counts.iter_mut().enumerate().filter(|(_, n)| **n == copies) {
                keys |= 1 << key;
                *n = 0;
            }
            chords.push(Chord { slot, vel, len: len.wrapping_add(1), copies, keys });
        }
    }
}

/// Stores each distinct chunk once while tracks are packed in parallel. Sharded by key, so
/// threads rarely wait on each other. Equal keys only count after the bytes compare equal, so
/// chance can't put wrong notes into a song.
pub(super) struct Dedup {
    shards: Vec<Mutex<Shard>>,
    /// Longer passages, by what they are made from.
    pub repeats: super::repeats::Repeats,
}

#[derive(Default)]
struct Shard {
    index: std::collections::HashMap<u128, u32, std::hash::BuildHasherDefault<Mixed>>,
    chunks: Vec<Chunk>,
    bytes: Vec<u8>,
}

/// The index's keys are well mixed already.
#[derive(Default)]
struct Mixed(u64);

impl std::hash::Hasher for Mixed {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("only u128 keys")
    }
    fn write_u128(&mut self, key: u128) {
        self.0 = key as u64;
    }
}

impl Dedup {
    const SHARD_BITS: u32 = 6;

    pub fn new() -> Self {
        Self { shards: (0..1 << Self::SHARD_BITS).map(|_| Default::default()).collect(), repeats: super::repeats::Repeats::new() }
    }

    /// Id of a chunk (stored if new): its index in its shard, and the shard.
    fn insert(&self, key: (u64, u64), chunk: &[u8]) -> u32 {
        let s = (key.0 & ((1 << Self::SHARD_BITS) - 1)) as usize;
        let id = |local: u32| local << Self::SHARD_BITS | s as u32;
        let mut shard = self.shards[s].lock().unwrap();
        let shard = &mut *shard;
        let new = shard.chunks.len() as u32;
        let found = *shard.index.entry((key.0 as u128) << 64 | key.1 as u128).or_insert(new);
        if let Some(c) = shard.chunks.get(found as usize) {
            if &shard.bytes[c.start as usize..][..c.len as usize] == chunk {
                return id(found);
            }
        }
        assert!(new < 1 << (32 - Self::SHARD_BITS), "too many distinct chunks");
        shard.chunks.push(Chunk { start: shard.bytes.len() as u64, len: chunk.len() as u32 });
        shard.bytes.extend_from_slice(chunk);
        id(new)
    }

    /// Build the final store and chunk table by appending the shards one after another,
    /// freeing each as it's copied: peak memory is the packed size plus one shard, not
    /// twice the packed size. Rewrites `tracks`' ids into table indices.
    pub fn finish<'a>(self, tracks: impl Iterator<Item = &'a mut Vec<u32>>) -> (Vec<u8>, Vec<Chunk>) {
        drop(self.repeats);
        let mut shards: Vec<Shard> = self.shards.into_iter().map(|m| m.into_inner().unwrap()).collect();
        // Only needed while inserting.
        for s in &mut shards {
            s.index = Default::default();
        }
        let mut store = Vec::with_capacity(shards.iter().map(|s| s.bytes.len()).sum::<usize>() + PADDING);
        let mut chunks = Vec::with_capacity(shards.iter().map(|s| s.chunks.len()).sum());
        // Table index of each shard's first chunk.
        let mut first = Vec::with_capacity(shards.len());
        for s in &mut shards {
            first.push(chunks.len() as u32);
            let base = store.len() as u64;
            store.extend_from_slice(&s.bytes);
            chunks.extend(s.chunks.iter().map(|c| Chunk { start: c.start + base, len: c.len }));
            *s = Shard::default();
        }
        store.extend_from_slice(&[0; PADDING]);
        for refs in tracks {
            for id in refs.iter_mut() {
                let (s, local) = ((*id & ((1 << Self::SHARD_BITS) - 1)) as usize, *id >> Self::SHARD_BITS);
                *id = first[s] + local;
            }
        }
        (store, chunks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a track has, moment by moment.
    #[derive(Clone, Debug, PartialEq)]
    enum Item {
        Chords(Vec<Chord>),
        Other(u8, u8, u8, Vec<u8>),
    }

    struct Stored {
        refs: Vec<u32>,
        store: Vec<u8>,
        chunks: Vec<Chunk>,
    }

    impl Stored {
        fn track(&self) -> Track<'_> {
            Track { refs: &self.refs, chunks: &self.chunks, store: &self.store }
        }
    }

    fn store(items: &[(u64, Item)]) -> Stored {
        let dedup = Dedup::new();
        let mut w = Writer::new(&dedup);
        for (tick, item) in items {
            match item {
                Item::Chords(c) => w.moment(*tick, &mut c.clone()),
                Item::Other(status, d1, d2, payload) => w.other(*tick, *status, *d1, *d2, payload),
            }
        }
        w.flush();
        let mut refs = std::mem::take(&mut w.refs);
        drop(w);
        let (store, chunks) = dedup.finish(std::iter::once(&mut refs));
        Stored { refs, store, chunks }
    }

    fn item(m: Moment, store: &[u8]) -> Item {
        match m {
            Moment::Chords(c) => Item::Chords(c.to_vec()),
            Moment::Other(Record::Other { status, d1, d2 }) => Item::Other(status, d1, d2, vec![]),
            Moment::Other(Record::Sysex { status, at, len }) => Item::Other(status, 0, 0, store[at..at + len as usize].to_vec()),
            Moment::Other(Record::Note { .. }) => unreachable!(),
        }
    }

    /// Moments of every kind: keys in rows, scattered, all of them, high ones, chords that change a
    /// little from one moment to the next, many copies, long waits, controllers and SysEx.
    fn music(n: usize, seed: u64) -> Vec<(u64, Item)> {
        let mut seed = seed;
        let mut rand = move |n: u64| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (seed >> 33) % n };
        let (mut tick, mut out) = (0u64, vec![]);
        let mut chords: Vec<Chord> = vec![];
        for _ in 0..n {
            tick += [0, 1, 1, rand(100), rand(100_000), 1 << rand(40)][rand(6) as usize];
            if rand(12) == 0 {
                let ch = rand(16) as u8;
                out.push((tick, match rand(4) {
                    0 => Item::Other(0xB0 | ch, rand(128) as u8, rand(128) as u8, vec![]),
                    1 => Item::Other(0xC0 | ch, rand(128) as u8, 0, vec![]),
                    2 => Item::Other(0xE0 | ch, rand(128) as u8, rand(128) as u8, vec![]),
                    _ => Item::Other([0xF0, 0xF7][rand(2) as usize], 0, 0, (0..1 + rand(400)).map(|i| i as u8).collect()),
                }));
                continue;
            }
            // mostly the last moment's chords with something changed
            if rand(4) == 0 { chords.clear(); }
            for c in &mut chords {
                match rand(6) { 0 => c.vel = 1 + rand(127) as u8, 1 => c.len = rand(300) as u32, 2 => c.keys = c.keys.rotate_left(1), _ => {} }
            }
            while chords.is_empty() || rand(3) == 0 {
                let keys = match rand(5) {
                    0 => 1 << rand(128),
                    1 => row(rand(100) as u8, 1 + rand(28) as u8),
                    2 => (0..2 + rand(5)).fold(0, |k, _| k | 1 << rand(128)),
                    3 => row(0, 128) & (rand(u32::MAX as u64) as u128 * 0x1_0000_0001_0000_0001),
                    _ => (0..3).fold(0, |k, i| k | row(i * 40, 9 + rand(20) as u8)),
                };
                let len = match rand(3) { 0 => 0, 1 => u32::MAX - rand(3) as u32, _ => 1 + rand(1000) as u32 };
                let slots = if rand(3) == 0 { 32 } else { 3 };
                chords.push(Chord { slot: rand(slots) as u8, vel: 1 + rand(127) as u8, len, copies: [1, 1, 2, 30, 31, 1000][rand(6) as usize], keys: keys.max(1) });
            }
            chords.sort_by_key(|c| (c.slot, c.len.wrapping_sub(1), c.vel, c.keys.trailing_zeros()));
            out.push((tick, Item::Chords(chords.clone())));
        }
        out
    }

    #[test]
    fn moments_read_back_as_they_were_written() {
        for seed in 1..40 {
            let music = music(1500, seed);
            let s = store(&music);
            assert!(s.chunks.len() > 20 && s.chunks.iter().all(|c| c.len < 8192), "{}", s.chunks.len());
            let (mut place, mut dec, mut got) = (Place::default(), ChordReader::default(), vec![]);
            dec.read_to(s.track(), &mut place, u64::MAX, |tick, m| { got.push((tick, item(m, &s.store))); true });
            assert!(got == music, "seed {seed}");
            assert_eq!(place.next_tick(s.track()), None);
        }
    }

    /// Reading on from any place, with a reader that was anywhere else before, or by single steps, or
    /// up to some tick at a time.
    #[test]
    fn reading_goes_on_from_any_place() {
        let music = music(1500, 77);
        let s = store(&music);
        let t = s.track();
        let (mut place, mut dec) = (Place::default(), ChordReader::default());
        let mut places = vec![];
        for (tick, want) in &music {
            places.push(place);
            assert_eq!(place.next_tick(t), Some(*tick));
            assert!(dec.next(t, &mut place, *tick).is_none());
            let (at, m) = dec.next(t, &mut place, tick + 1).unwrap();
            assert_eq!((at, item(m, &s.store)), (*tick, want.clone()));
        }
        assert!(dec.next(t, &mut place, u64::MAX).is_none());
        for i in 0..places.len() * 2 {
            let from = i * 7919 % places.len();
            let mut place = places[from];
            let (mut got, mut left) = (vec![], 1 + i % 5);
            dec.read_to(t, &mut place, u64::MAX, |tick, m| { got.push((tick, item(m, &s.store))); left -= 1; left > 0 });
            assert!(got[..] == music[from..][..got.len()] && (got.len() == 1 + i % 5 || from + got.len() == music.len()), "from {from}");
            assert_eq!(place, places.get(from + got.len()).copied().unwrap_or(place));
        }
        let (mut place, mut got, mut end) = (Place::default(), vec![], 0);
        while place.next_tick(t).is_some() {
            end = (end + 1000).max(place.next_tick(t).unwrap());
            dec.read_to(t, &mut place, end, |tick, m| { assert!(tick < end); got.push((tick, item(m, &s.store))); true });
        }
        assert!(got == music);
    }

    #[test]
    fn repeated_music_is_stored_once() {
        let once = music(3000, 5);
        let end = once.last().unwrap().0 + 100;
        let twice: Vec<_> = once.iter().cloned().chain(once.iter().map(|(t, i)| (t + end, i.clone()))).collect();
        let (one, two) = (store(&once), store(&twice));
        assert!(two.store.len() < one.store.len() + 4096, "{} and {}", one.store.len(), two.store.len());
        assert_eq!((std::mem::size_of::<Place>(), std::mem::size_of::<ChordReader>()), (16, 64));
    }

    #[test]
    fn the_shortest_way_to_write_keys_is_taken() {
        let size = |keys: u128| {
            let c = Chord { slot: 0, vel: 100, len: 5, copies: 1, keys };
            store(&[(0, Item::Chords(vec![c]))]).store.len() - PADDING - 1 - 4 // wait, head, flags, velocity, length
        };
        assert_eq!(size(1 << 60), 2);
        assert_eq!(size(row(3, 88)), 3);
        assert_eq!(size(1 << 3 | 1 << 90 | 1 << 127), 5);
        assert_eq!(size(row(0, 20) | row(90, 20)), 6);
        assert_eq!(size(0x5555 << 40), 4);
        let again = [(0, Item::Chords(vec![Chord { slot: 2, vel: 9, len: 5, copies: 1, keys: 7 << 50 }])), (1, Item::Chords(vec![Chord { slot: 2, vel: 9, len: 5, copies: 1, keys: 7 << 50 }]))];
        assert_eq!(store(&again).store.len() - store(&again[..1]).store.len(), 2);
    }

    #[test]
    fn a_chord_gives_its_keys_from_the_lowest_on() {
        for (slot, keys) in [(3, 1u128), (3, 1 << 127), (19, 1 << 63 | 1 << 64), (0, u128::MAX), (0, 1 << 5 | 1 << 100)] {
            let c = Chord { slot, vel: 1, len: 1, copies: 2, keys };
            let want: Vec<u8> = (0..128).filter(|k| keys >> k & 1 != 0).map(|k| k as u8 + if slot >= 16 { 128 } else { 0 }).collect();
            assert_eq!(c.keys().collect::<Vec<_>>(), want);
            let mut keys = [0; 128];
            assert_eq!(c.write_keys(&mut keys), want.len());
            assert_eq!(keys[..want.len()], want);
            assert_eq!(c.notes(), 2 * want.len() as u64);
        }
    }
}
