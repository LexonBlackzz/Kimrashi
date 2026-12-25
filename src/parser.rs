use std::fs::File;
use std::io::{Error as IoError, Read};
use std::collections::HashMap;
use std::path::Path;

use rayon::prelude::*;

use crate::tempo::Tempos;

mod cut;

// ------------------------------------------------------------------
// Error Type
// ------------------------------------------------------------------
#[derive(Debug)]
pub struct ParseError(String);

impl From<IoError> for ParseError {
    fn from(e: IoError) -> Self {
        ParseError(e.to_string())
    }
}
impl From<&str> for ParseError {
    fn from(s: &str) -> Self {
        ParseError(s.to_string())
    }
}
impl From<String> for ParseError {
    fn from(s: String) -> Self {
        ParseError(s)
    }
}
impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MIDI Parse Error: {}", self.0)
    }
}

/// Bytes of a MIDI file that may know some tracks are repeats of the one just read
/// (see `archive`): then they need not be read, parsed or stored again.
pub trait Source: Read {
    /// The track that just ended spanned bytes `start..end` of the file. How many more
    /// identical tracks follow it, whose bytes will not be supplied?
    fn extra_copies(&mut self, _start: u64, _end: u64) -> u64 {
        0
    }

    /// A source not yet read that is xz streams, each stream repeated a number of times
    /// in a row, can hand over one copy of each stream and its count, so that the
    /// repeats need not be produced and read. (Nothing is consumed: `None` leaves the
    /// source as it was.)
    fn xz_runs(&mut self) -> Option<Vec<(Vec<u8>, u64)>> {
        None
    }

    /// At the end of the file: copies counted while reading on, as (the `start` of a track
    /// given to `extra_copies`, how many more copies of it there were).
    fn late_copies(&mut self) -> Vec<(u64, u64)> {
        Vec::new()
    }
}

/// A plain reader as a `Source`: no repeats.
pub struct Plain<R>(pub R);

impl<R: Read> Read for Plain<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl<R: Read> Source for Plain<R> {}

impl<S: Source + ?Sized> Source for Box<S> {
    fn extra_copies(&mut self, start: u64, end: u64) -> u64 {
        (**self).extra_copies(start, end)
    }

    fn xz_runs(&mut self) -> Option<Vec<(Vec<u8>, u64)>> {
        (**self).xz_runs()
    }

    fn late_copies(&mut self) -> Vec<(u64, u64)> {
        (**self).late_copies()
    }
}

/// How a load is going, and a way to stop it: the bytes read so far (for a progress
/// bar), and a flag that makes the next read fail.
#[derive(Default)]
pub struct Progress {
    pub bytes: std::sync::atomic::AtomicU64,
    cancelled: std::sync::atomic::AtomicBool,
    /// Details for the loading window. Updated once per finished track (or archive
    /// layer), never per event, so they cost the parse nothing.
    pub tracks_total: std::sync::atomic::AtomicU64,
    pub tracks_done: std::sync::atomic::AtomicU64,
    /// Uncompressed MIDI bytes parsed so far (repeated tracks included).
    pub midi_bytes: std::sync::atomic::AtomicU64,
    pub notes: std::sync::atomic::AtomicU64,
    /// The archive layers unwrapped so far, e.g. "7z â€º xz".
    pub layers: std::sync::Mutex<String>,
    /// Bytes of an xz layer scanned for repeats so far (see `archive`), and, once a track
    /// has been seen, how many such bytes one track takes (so a total can be guessed).
    pub scan_done: std::sync::atomic::AtomicU64,
    /// Read every repeat of a track instead of trusting a pattern that checks out (see
    /// `archive`), and how many tracks were taken on trust.
    pub verify_all: std::sync::atomic::AtomicBool,
    pub trusted_tracks: std::sync::atomic::AtomicU64,
    /// Notes and bytes found so far in the giant tracks under way (not in `notes` and
    /// `midi_bytes` yet).
    pub live_notes: std::sync::atomic::AtomicU64,
    pub live_bytes: std::sync::atomic::AtomicU64,
    pub scan_unit: std::sync::atomic::AtomicU64,
    /// An FL project being turned into MIDI (see `archive`): the step under way ("" when
    /// none), how far it is (`flp_done` of `flp_total`: bytes while reading and parsing,
    /// ticks while building the MIDI), notes written so far, and the project's summary.
    pub flp_stage: std::sync::Mutex<&'static str>,
    pub flp_done: std::sync::atomic::AtomicU64,
    pub flp_total: std::sync::atomic::AtomicU64,
    pub flp_notes: std::sync::atomic::AtomicU64,
    pub flp_stats: std::sync::Mutex<String>,
    /// Asked for: an FL project's opening packed first and left in `early` (with the tick
    /// it was cut at), to play while the whole song loads.
    pub quick_flp: std::sync::atomic::AtomicBool,
    pub early: std::sync::Mutex<Option<(MidiFile, u64)>>,
    /// Which file to load from an archive holding several (see `archive::choices`);
    /// `None` loads the largest.
    pub entry: std::sync::Mutex<Option<String>>,
}

impl Progress {
    pub fn cancel(&self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// A track of `bytes` (standing for `copies` identical ones) holding `notes` is packed.
    pub fn track_done(&self, bytes: u64, copies: u64, notes: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.tracks_done.fetch_add(copies, Relaxed);
        self.midi_bytes.fetch_add((bytes + 8) * copies, Relaxed);
        self.notes.fetch_add(notes, Relaxed);
    }

    /// Count `n` more bytes read; fails if the load was cancelled.
    pub fn add(&self, n: u64) -> std::io::Result<()> {
        use std::sync::atomic::Ordering::Relaxed;
        if self.cancelled.load(Relaxed) {
            return Err(IoError::new(std::io::ErrorKind::Other, "Load cancelled"));
        }
        self.bytes.fetch_add(n, Relaxed);
        Ok(())
    }
}

// ------------------------------------------------------------------
// Packed track format
// ------------------------------------------------------------------
//
// Each track is re-encoded into a compact byte stream, one record per note:
//
//   record  = vlv(delta << 2 | flags) [status] data
//   status  = only written when it differs from the previous record's (running status)
//   data    = 0x9n note:   key, [velocity], [vlv(duration + 1)]   (duration 0 = never released)
//             0xAn/Bn/En:  d1, d2
//             0xCn/Dn:     d1
//             0xF0/0xF7:  vlv(length), payload (SysEx; status always written; see `MAX_SYSEX`)
//   flags   = bit 0: velocity present, bit 1: duration present (notes only).
//             When absent, the note reuses the track's previous velocity / duration
//             (running velocity / running duration).
//
// Each track's bytes are then cut into chunks (a few hundred bytes, always at a record boundary,
// at content-defined points so a repeated passage is cut the same way wherever it
// appears) and every distinct chunk is stored once: a track is a list of chunk ids.
// Merged black MIDIs repeat themselves a lot, so this shrinks them several times over
// at no decoding cost. Decoding state carries across chunks, so a chunk can be shared
// between places with different running velocity, duration or time.
//
// Note-offs (0x8n and 0x9n vel 0) are not stored: they're folded into the note's
// duration, and playback regenerates them. Meta events except tempo and SysEx are
// dropped (never sent during playback). SysEx is kept inline, except in tracks split by
// channel (it belongs to no channel) and past `MAX_SYSEX` bytes. Deltas are mostly < 32, so the flags ride
// along for free: a note repeating its track's velocity and length costs 2 bytes.

/// One decoded record of a packed track.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Record {
    /// `dur` is None for a note that is never released.
    Note { ch: u8, key: u8, vel: u8, dur: Option<u32> },
    Other { status: u8, d1: u8, d2: u8 },
    /// SysEx (`status` 0xF0) or an escaped message (0xF7): `len` payload bytes at `at` in
    /// `MidiFile::store`. An 0xF0 message is sent as 0xF0 followed by the payload.
    Sysex { status: u8, at: usize, len: u32 },
}

/// A packed track: its chunks, in order (see `MidiFile::track`).
#[derive(Clone, Copy)]
pub struct Track<'a> {
    refs: &'a [u32],
    chunks: &'a [Chunk],
    store: &'a [u8],
}

/// A distinct chunk's place in `MidiFile::store`.
#[derive(Clone, Copy, Debug)]
pub struct Chunk {
    start: u64,
    len: u32,
}

/// What `TrackReader::read_to` gives: one record, or several notes at once.
#[derive(Clone, Copy, Debug)]
pub enum Bulk {
    /// 1 to 16 notes that share all but their keys, which are the `n` from `at` on. `dur` is
    /// their duration + 1, 0 if they are never released.
    Notes { ch: u8, vel: u8, dur: u32, at: usize, n: usize },
    Other(Record),
}

/// Read position in a packed track. Cheap to copy, so callers can peek ahead.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrackReader {
    /// Position in `MidiFile::store`, and how much of the current chunk is left there. Within
    /// a chunk, reading is a plain walk through the store.
    pos: usize,
    left: u32,
    /// The next chunk to enter (index into the track's chunk list).
    next_chunk: u32,
    /// Absolute tick of the last record read.
    tick: u64,
    running: u8,
    /// Running velocity and encoded duration (duration + 1, 0 = never released).
    vel: u8,
    dur: u32,
}

impl TrackReader {
    /// Where the next record starts, the end of its chunk, and the next chunk to enter
    /// after that. Records never span chunks, and chunks are never empty.
    #[inline]
    fn locate(&self, t: Track) -> Option<(usize, usize, u32)> {
        if self.left > 0 {
            return Some((self.pos, self.pos + self.left as usize, self.next_chunk));
        }
        let c = t.chunks[*t.refs.get(self.next_chunk as usize)? as usize];
        let start = c.start as usize;
        Some((start, start + c.len as usize, self.next_chunk + 1))
    }

    /// Tick of the next record, without consuming it.
    #[inline]
    pub fn peek_tick(&self, t: Track) -> Option<u64> {
        let (pos, _, _) = self.locate(t)?;
        let (v, _) = get_vlv(t.store, pos);
        Some(self.tick.wrapping_add(v >> 2))
    }

    /// Decode the next record and its tick if the tick is below `limit`; otherwise leave
    /// the reader as it is.
    #[inline]
    pub fn next_before(&mut self, t: Track, limit: u64) -> Option<(u64, Record)> {
        let (pos, end, next_chunk) = self.locate(t)?;
        let (v, p) = get_vlv(t.store, pos);
        let at = self.tick.wrapping_add(v >> 2);
        if at >= limit {
            return None;
        }
        self.next_chunk = next_chunk;
        self.tick = at;
        Some((at, self.body(t.store, v, p, end)))
    }

    /// Right after a note record: the records that follow it while they are plain notes at
    /// the same tick (two bytes each: no delay, velocity or duration of their own), up to 16
    /// and within the chunk. Consumes them, puts their keys in `keys`, and returns their
    /// channel, velocity, duration and how many there are. None if there is none, and then
    /// nothing is consumed. Dense black MIDI is mostly this.
    #[inline]
    pub fn same_tick_run(&mut self, t: Track, keys: &mut [u8; 16]) -> Option<(u8, u8, Option<u32>, usize)> {
        if self.running & 0xF0 != 0x90 {
            return None;
        }
        let b = &t.store[self.pos..][..self.left as usize];
        // A plain record: its first byte (delta and flags) zero, its second (key) without the
        // high bit.
        let n = if b.len() >= 32 {
            // Eight bytes at a time: the first bad bit is in the first record that isn't plain.
            let mut n = 16;
            for (i, w) in b[..32].chunks_exact(8).enumerate() {
                let bad = u64::from_le_bytes(w.try_into().unwrap()) & 0x80FF_80FF_80FF_80FF;
                if bad != 0 {
                    n = i * 4 + (bad.trailing_zeros() / 16) as usize;
                    break;
                }
            }
            n
        } else {
            b.chunks_exact(2).take_while(|r| r[0] == 0 && r[1] < 0x80).count()
        };
        if n == 0 {
            return None;
        }
        for (i, k) in keys[..n].iter_mut().enumerate() {
            *k = b[2 * i + 1];
        }
        self.pos += 2 * n;
        self.left -= 2 * n as u32;
        Some((self.running & 0x0F, self.vel, self.dur.checked_sub(1), n))
    }

    /// Read on to `end` (not including it), or until `out` returns false, which gets the tick of
    /// what is read. Notes' keys go to `keys` from `at` on, where there must be 16 bytes
    /// more than are used.
    ///
    /// The same as `next_before` over and over, but a chunk is walked in one go, with the
    /// position and the running values in registers.
    pub fn read_to(&mut self, t: Track, end: u64, keys: &mut [u8], at: &mut usize, mut out: impl FnMut(u64, Bulk) -> bool) {
        while let Some((start, stop, next_chunk)) = self.locate(t) {
            let b = &t.store[..stop];
            let Self { mut tick, mut running, mut vel, mut dur, .. } = *self;
            let (mut p, mut k, mut go_on) = (start, *at, true);
            while go_on && p < stop {
                let (v, mut q) = get_vlv(b, p);
                let now = tick.wrapping_add(v >> 2);
                if now >= end {
                    go_on = false;
                    break;
                }
                tick = now;
                let status = if b[q] & 0x80 != 0 { b[q] } else { running };
                if !matches!(status & 0xF0, 0x80 | 0x90) {
                    let mut r = Self { tick, running, vel, dur, ..*self };
                    let rec = r.body(b, v, q, stop);
                    (p, running) = (r.pos, r.running);
                    go_on = out(tick, Bulk::Other(rec));
                    continue;
                }
                q += (b[q] >> 7) as usize;
                running = status;
                let room = &mut keys[k..k + 16];
                room[0] = b[q] | (!running & 0x10) << 3;
                q += 1;
                if v & 1 != 0 {
                    vel = b[q];
                    q += 1;
                }
                if v & 2 != 0 {
                    let (d, after) = get_vlv(b, q);
                    (dur, q) = (d as u32, after);
                }
                // The plain notes after it: no delay, velocity or duration of their own.
                let mut n = 1;
                while n < 16 && q + 1 < stop && b[q] == 0 && b[q + 1] < 0x80 && running & 0xF0 == 0x90 {
                    room[n] = b[q + 1];
                    (n, q) = (n + 1, q + 2);
                }
                p = q;
                go_on = out(tick, Bulk::Notes { ch: running & 0x0F, vel, dur, at: k, n });
                k += n;
            }
            if p == start {
                return;
            }
            *self = Self { pos: p, left: (stop - p) as u32, next_chunk, tick, running, vel, dur };
            *at = k;
            if !go_on {
                return;
            }
        }
    }

    /// Decode the next record and its absolute tick.
    #[inline]
    pub fn next(&mut self, t: Track) -> Option<(u64, Record)> {
        let (pos, end, next_chunk) = self.locate(t)?;
        self.next_chunk = next_chunk;
        let (v, p) = get_vlv(t.store, pos);
        self.tick = self.tick.wrapping_add(v >> 2);
        Some((self.tick, self.body(t.store, v, p, end)))
    }

    /// Decode a record's status and data, starting at `p` after its delta+flags `v`, in a chunk
    /// that ends at `end`.
    #[inline]
    fn body(&mut self, data: &[u8], v: u64, mut p: usize, end: usize) -> Record {
        if data[p] & 0x80 != 0 {
            self.running = data[p];
            p += 1;
        }
        let status = self.running;
        let rec = match status & 0xF0 {
            0x80 | 0x90 => {
                let key = data[p] | (!status & 0x10) << 3;
                p += 1;
                if v & 1 != 0 {
                    self.vel = data[p];
                    p += 1;
                }
                if v & 2 != 0 {
                    let (dur, end) = get_vlv(data, p);
                    self.dur = dur as u32;
                    p = end;
                }
                Record::Note {
                    ch: status & 0x0F,
                    key,
                    vel: self.vel,
                    dur: self.dur.checked_sub(1),
                }
            }
            0xC0 | 0xD0 => {
                p += 1;
                Record::Other { status, d1: data[p - 1], d2: 0 }
            }
            0xF0 => {
                let (len, at) = get_vlv(data, p);
                p = at + len as usize;
                Record::Sysex { status, at, len: len as u32 }
            }
            _ => {
                p += 2;
                Record::Other { status, d1: data[p - 2], d2: data[p - 1] }
            }
        };
        self.pos = p;
        self.left = (end - p) as u32;
        rec
    }
}

#[derive(Debug, Default)]
pub struct MidiFile {
    pub division: u16,
    /// Each track's chunk ids, in order (see format above and `track`). Identical tracks share
    /// one list: merged black MIDIs are mostly copies, and the lists were most of the memory.
    pub tracks: Vec<std::sync::Arc<[u32]>>,
    /// For each packed track, the track of the file it came from (a big track may have
    /// been split by channel, see `pack_track_split`).
    pub track_origin: Vec<u32>,
    /// How many tracks of the file each packed track stands for (more than 1 when
    /// identical tracks follow each other; see `Source`).
    pub track_copies: Vec<u64>,
    /// Number of tracks in the file.
    pub source_tracks: usize,
    /// How many of those have notes.
    pub note_tracks: usize,
    /// The channels with notes, a bit each.
    pub channels_used: u16,
    /// Distinct chunks: where each lives in `store`.
    pub chunks: Vec<Chunk>,
    /// Every distinct chunk's bytes, stored once.
    pub store: Vec<u8>,
    /// Size of the packed tracks before deduplication.
    pub logical_bytes: u64,
    /// Every Set Tempo meta event.
    pub tempos: std::sync::Arc<Tempos>,
    /// Tick of the last event of any kind, across all tracks.
    pub end_tick: u64,
    pub note_count: u64,
    /// Lowest and highest key played, if there are any notes.
    pub pitch_range: Option<(u8, u8)>,
    /// Size of the (uncompressed) MIDI data.
    pub file_bytes: u64,
    /// Time spent parsing and packing the tracks.
    pub parse_time: std::time::Duration,
    /// When loaded from an archive: its format(s), outermost first ("7z â€º xz"), and
    /// size on disk.
    pub source: Option<(String, u64)>,
    /// How notes packed (see `PackStats`).
    pub pack_stats: PackStats,
}

/// What it took to pack the notes: a note is 2 bytes (delta+flags, key) unless it
/// needs any of these extras. Shown in the load info, to guide further compression.
#[derive(Clone, Copy, Debug, Default)]
pub struct PackStats {
    pub notes: u64,
    /// Notes that repeated their track's velocity and duration and fit a 1-byte delta.
    pub two_byte: u64,
    pub new_velocity: u64,
    pub new_duration: u64,
    /// Bytes spent on durations (when not repeated).
    pub duration_bytes: u64,
    /// Notes whose delta+flags needed more than 1 byte.
    pub long_delta: u64,
    /// Notes that needed a status byte (channel change, or after another event type).
    pub status_byte: u64,
    /// Bytes of non-note events (controllers, pitch bend, ...).
    pub other_bytes: u64,
}

impl PackStats {
    fn add(&mut self, o: &PackStats) {
        self.notes += o.notes;
        self.two_byte += o.two_byte;
        self.new_velocity += o.new_velocity;
        self.new_duration += o.new_duration;
        self.duration_bytes += o.duration_bytes;
        self.long_delta += o.long_delta;
        self.status_byte += o.status_byte;
        self.other_bytes += o.other_bytes;
    }
}

impl MidiFile {
    /// Memory used by the packed song: chunk bytes, chunk table, track chunk lists and tempo changes.
    pub fn packed_bytes(&self) -> u64 {
        let mut lists = std::collections::HashSet::new();
        let refs: usize = self.tracks.iter().filter(|t| lists.insert(t.as_ptr())).map(|t| t.len()).sum();
        (self.store.len() + self.chunks.len() * std::mem::size_of::<Chunk>() + refs * 4 + self.tempos.bytes()) as u64
    }

    /// A SysEx record's payload.
    pub fn sysex(&self, at: usize, len: u32) -> &[u8] {
        &self.store[at..at + len as usize]
    }

    pub fn track(&self, i: usize) -> Track<'_> {
        Track {
            refs: &self.tracks[i],
            chunks: &self.chunks,
            store: &self.store,
        }
    }
}

// ------------------------------------------------------------------
// Public entry
// ------------------------------------------------------------------
impl MidiFile {
    /// Open and parse a MIDI file, packing tracks in parallel. Each worker thread reads
    /// one track at a time through a small reused window with its own file handle, so
    /// raw bytes never pile up in memory (even for one huge track) and threads don't
    /// contend on page faults. Tracks so big that all others would be done long before
    /// them (bigger than a thread's share of the file) are packed in pieces (see `cut`).
    /// `vel_levels` (1..=127) quantizes velocities: 127 keeps them exact, fewer levels
    /// make running velocity hit more often (1 = every note the same velocity).
    /// `progress` is increased by each track's byte size as it's packed (for a progress bar).
    pub fn open_and_parse<P: AsRef<Path>>(
        path: P,
        vel_levels: u8,
        progress: &Progress,
    ) -> Result<Self, ParseError> {
        let threads = rayon::current_num_threads();
        let giant = |track: usize, file: u64| threads >= SPLIT_THREADS && track >= SPLIT_MIN && track as u64 > file / threads as u64;
        Self::open_and_parse_with(path.as_ref(), vel_levels, giant, cut::PIECE_EVENTS, progress)
    }

    /// `giant` says which tracks to cut, by their size and the file's.
    fn open_and_parse_with(
        path: &Path,
        vel_levels: u8,
        giant: impl Fn(usize, u64) -> bool + Sync,
        piece_events: u32,
        progress: &Progress,
    ) -> Result<Self, ParseError> {
        let file = File::open(path)?;
        let file_bytes = file.metadata()?.len();

        let mut hdr = [0u8; 14];
        let _ = read_at(&file, 0, &mut hdr);
        if &hdr[..4] != b"MThd" {
            // Not a plain MIDI: maybe an archive or compressed file containing one.
            return crate::archive::open(path, vel_levels, progress);
        }
        let (num_tracks, division) = parse_header(&hdr)?;

        // Step 1: locate the track chunks (offset, length).
        let mut chunks: Vec<(u64, usize)> = Vec::with_capacity(num_tracks as usize);
        let mut pos = 14u64;
        // The header's count is a minimum: giant files have more tracks than its 16 bits
        // can say, so tracks are read to the end of the file. What follows is ignored
        // if it isn't a track.
        let mut n = 0;
        while n < num_tracks as usize || pos < file_bytes {
            let extra = n >= num_tracks as usize;
            n += 1;
            let mut h = [0u8; 8];
            if read_at(&file, pos, &mut h).is_err() {
                if extra { break } else { return Err("Truncated MIDI file".into()) }
            }
            if &h[..4] != b"MTrk" {
                if extra { break } else { return Err("Invalid MTrk header".into()) }
            }
            let len = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as u64;
            if pos + 8 + len > file_bytes {
                return Err("Truncated MIDI file".into());
            }
            chunks.push((pos + 8, len as usize));
            pos += 8 + len;
        }

        // Step 2: read and pack each track in parallel.
        progress.tracks_total.store(num_tracks as u64, std::sync::atomic::Ordering::Relaxed);
        let parse_start = std::time::Instant::now();
        let dedup = Dedup::new();
        // A big track whose channels are all busy can use more cores (see
        // `pack_track_split`), if few tracks are big, so that other tracks aren't
        // already keeping the cores busy.
        let threads = rayon::current_num_threads();
        let big = chunks.iter().filter(|c| c.1 >= SPLIT_MIN).count();
        let can_split = threads >= SPLIT_THREADS && big * 4 <= threads;
        let giant = |len| giant(len, file_bytes);
        // (The budget only keeps the cutters from running far ahead: pieces stay on disk.)
        let (budget, unseen) = (ByteBudget::new(LOADING_MAX), Progress::default());
        let crew = cut::Crew::new(&budget, &dedup, vel_levels, piece_events, Some(path), progress);
        let crew_threads = if chunks.iter().any(|c| giant(c.1)) { threads } else { 0 };
        let packed: Vec<Vec<PackedTrack>> = crew.with(crew_threads, || chunks
            .into_par_iter()
            .map_init(
                || (File::open(path), vec![0u8; WINDOW], Scratch::default()),
                |(file, window, scratch), (offset, len)| {
                    let file = file.as_ref().map_err(|e| ParseError(e.to_string()))?;
                    let src = FileAt { file, offset, progress };
                    let split = can_split && len >= SPLIT_MIN && {
                        let unseen = Progress::default();
                        let head = FileAt { file, offset, progress: &unseen };
                        spread_over_channels(&mut Input::streaming(window, head, len.min(SNIFF)))
                    };
                    let packed = if split {
                        pack_track_split(&mut Input::streaming(window, src, len), vel_levels, &dedup, SPLIT_BATCH)
                    } else if giant(len) {
                        // (the threads that pack its pieces count what they read, not this one)
                        crew.pack(&mut Input::streaming(window, cut::OnDisk::new(file, offset, &unseen), len)).map(|t| vec![t])
                    } else {
                        pack_track(&mut Input::streaming(window, src, len), vel_levels, scratch, &dedup, None).map(|t| vec![t])
                    };
                    scratch.trim();
                    let _ = progress.add(8);
                    if let Ok(t) = &packed {
                        progress.track_done(len as u64, 1, t.iter().map(|t| t.note_count).sum());
                    }
                    packed
                },
            )
            .collect::<Result<_, _>>())?;
        Ok(Self::assemble(division, packed, dedup, file_bytes, parse_start.elapsed()).with_smpte_tempo(&hdr))
    }

    /// Parse a MIDI file from a sequential stream (e.g. a decompressor). One thread
    /// reads track chunks while the thread pool packs them; a bounded queue keeps only
    /// a few raw chunks in memory at a time. A track over `POOLED_MAX` never sits in memory
    /// whole: it is packed in pieces as they come (see `cut`), or, with few threads, by the
    /// reading thread itself.
    pub(crate) fn parse_stream(r: impl Source, vel_levels: u8, progress: &Progress) -> Result<Self, ParseError> {
        Self::parse_stream_with(r, vel_levels, POOLED_MAX, LOADING_MAX, cut::PIECE_EVENTS, progress)
    }

    fn parse_stream_with(mut r: impl Source, vel_levels: u8, pooled_max: usize, held_max: u64, piece_events: u32, progress: &Progress) -> Result<Self, ParseError> {
        let mut hdr = [0u8; 14];
        if r.read_exact(&mut hdr).is_err() || &hdr[..4] != b"MThd" {
            return Err("Not a MIDI file (invalid MThd header)".into());
        }
        let (num_tracks, division) = parse_header(&hdr)?;
        progress.tracks_total.store(num_tracks as u64, std::sync::atomic::Ordering::Relaxed);

        let parse_start = std::time::Instant::now();
        let mut file_bytes = 14u64;
        // (track, how many identical tracks follow it)
        let mut repeats: Vec<(usize, u64)> = Vec::new();
        let dedup = Dedup::new();
        let budget = ByteBudget::new(held_max);
        let threads = rayon::current_num_threads();
        let crew = cut::Crew::new(&budget, &dedup, vel_levels, piece_events, None, progress);
        // Blocks unpacked that no thread has begun to cut, of all giant tracks together.
        let ahead = ByteBudget::new((BLOCKS_AHEAD * cut::BLOCK) as u64);
        // Blocks of giant tracks handed back for reuse.
        let (block_tx, block_rx) = crossbeam_channel::bounded::<Vec<u8>>(BLOCKS_AHEAD);
        // (track, its bytes, whether the reading thread already found it is no copy)
        let (tx, rx) = crossbeam_channel::bounded::<(usize, Vec<u8>, bool)>(rayon::current_num_threads() * 2);
        // Track buffers handed back for reuse: allocating each anew page-faulted every byte in.
        // (Only new tracks need one, so a few will do; each kept one is memory held.)
        let (free_tx, free_rx) = crossbeam_channel::bounded::<Vec<u8>>(4);
        // Merged black MIDIs repeat whole tracks, not always in a row (one 17-billion-note file is
        // 98% copies of 1,390 tracks): a track whose bytes were seen is packed once, then copied.
        let seen = std::sync::Mutex::new(HashMap::<(u64, u64, usize), (usize, u64)>::new());
        let (read_result, packed, cut) = crew.with(if threads >= SPLIT_THREADS { threads } else { 0 }, || std::thread::scope(|s| {
            let (dedup, budget, seen, crew, ahead) = (&dedup, &budget, &seen, &crew, &ahead);
            // The threads that cut the giant tracks.
            let mut cutters = Vec::new();
            let packer = s.spawn(move || -> Result<Vec<(usize, Packed)>, ParseError> {
                let packed: Result<Vec<(usize, Packed)>, ParseError> = rx
                    .into_iter()
                    .par_bridge()
                    .map_init(Scratch::default, |scratch, (i, mut raw, new)| {
                        let key = raw_key(&raw);
                        // (the first copy, and its notes once packed: for the loading window)
                        let (first, notes) = if new { (i, 0) } else { *seen.lock().unwrap().entry(key).or_insert((i, 0)) };
                        let packed = if first != i {
                            progress.track_done(raw.len() as u64, 1, notes);
                            Ok((i, Packed::CopyOf(first)))
                        } else {
                            let packed = pack_track(&mut Input::whole(&mut raw), vel_levels, scratch, dedup, None);
                            if let Ok(t) = &packed {
                                progress.track_done(raw.len() as u64, 1, t.note_count);
                                seen.lock().unwrap().insert(key, (i, t.note_count));
                            }
                            scratch.trim();
                            packed.map(|t| (i, Packed::Own(t)))
                        };
                        budget.release(raw.len() as u64);
                        // Big buffers go back to the system rather than pile up here.
                        if raw.capacity() <= REUSED_MAX { let _ = free_tx.try_send(raw); }
                        packed
                    })
                    .collect();
                // (only then: giant tracks may still need it)
                if packed.is_err() { budget.close(); }
                packed
            });
            // Returns the tracks it packed itself (the big ones) and the copies it found.
            let read_result = (|| -> Result<(Vec<(usize, PackedTrack)>, Vec<(usize, usize)>), ParseError> {
                let (mut own, mut copies) = (Vec::new(), Vec::new());
                let (mut window, mut scratch) = (Vec::new(), Scratch::default());
                let mut i = 0usize;
                // Tracks up to `HOT_MAX` are read here and compared with every track before (see
                // `seen`): a copy goes no further, so its bytes never leave the CPU's cache (writing
                // every copy out to memory for a worker cost this thread, which all else waits on, a
                // third of its time).
                let mut hot = Vec::new();
                // (start, track, length) of each track read, and the copies counted later
                let mut placed: Vec<(u64, usize, u64)> = Vec::new();
                let mut late: Vec<(u64, u64)> = Vec::new();
                // The header's count is a minimum (see `open_and_parse`): the end of the
                // stream ends the file, and what isn't a track after the count is ignored.
                loop {
                    if budget.is_closed() {
                        break; // a track failed: whoever had it reports why
                    }
                    let extra = i >= num_tracks as usize;
                    let mut h = [0u8; 8];
                    let mut first = [0u8; 1];
                    if r.read(&mut first)? == 0 {
                        // The end: copies counted on the way make up the tracks not read.
                        late = r.late_copies();
                        let covered = i as u64 + late.iter().map(|l| l.1).sum::<u64>();
                        if extra || covered >= num_tracks as u64 { break } else { return Err("Truncated MIDI file".into()) }
                    }
                    h[0] = first[0];
                    if r.read_exact(&mut h[1..]).is_err() {
                        if extra { break } else { return Err("Truncated MIDI file".into()) }
                    }
                    if &h[..4] != b"MTrk" {
                        if extra { break } else { return Err("Invalid MTrk header".into()) }
                    }
                    let len = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as usize;
                    let start = file_bytes;
                    file_bytes += 8 + len as u64;
                    if len > pooled_max && threads >= SPLIT_THREADS {
                        // This thread only reads (what feeds it should never have to wait).
                        let (tx, blocks) = crossbeam_channel::unbounded();
                        let free = block_tx.clone();
                        cutters.push(s.spawn(move || {
                            let t = crew.pack(&mut Input::streaming(&mut vec![0; WINDOW], cut::Blocks::new(blocks, free, Some(ahead)), len));
                            match &t {
                                Ok(t) => progress.track_done(len as u64, 1, t.note_count),
                                Err(_) => {
                                    // Everyone else can stop.
                                    budget.close();
                                    ahead.close();
                                }
                            }
                            t.map(|t| (i, t))
                        }));
                        let mut left = len;
                        while left > 0 {
                            let n = left.min(cut::BLOCK);
                            if !ahead.acquire(n as u64) {
                                return Ok((own, copies)); // (the thread that failed reports why)
                            }
                            let mut block = block_rx.try_recv().unwrap_or_default();
                            block.resize(n, 0);
                            left -= n;
                            let read = r.read_exact(&mut block).map(|_| block);
                            let failed = read.is_err();
                            if tx.send(read).is_err() || failed {
                                return Ok((own, copies)); // (that thread reports why)
                            }
                        }
                    } else if len > pooled_max {
                        window.resize(WINDOW, 0);
                        let mut input = Input::streaming(&mut window, r.by_ref().take(len as u64), len);
                        let t = pack_track(&mut input, vel_levels, &mut scratch, dedup, Some(&progress.live_notes))?;
                        progress.live_notes.store(0, std::sync::atomic::Ordering::Relaxed);
                        progress.track_done(len as u64, 1, t.note_count);
                        own.push((i, t));
                        scratch.trim();
                    } else if len <= HOT_MAX {
                        // One big read (the decompressor pays per call) into the buffer this thread
                        // keeps; only its growth is ever zeroed.
                        if hot.len() < len { hot.resize(len, 0); }
                        r.read_exact(&mut hot[..len]).map_err(|_| "Truncated MIDI file")?;
                        let (first, notes) = *seen.lock().unwrap().entry(raw_key(&hot[..len])).or_insert((i, 0));
                        if first != i {
                            progress.track_done(len as u64, 1, notes);
                            copies.push((i, first));
                        } else {
                            // A new track: the pool packs a copy of it.
                            let mut raw = free_rx.try_recv().unwrap_or_default();
                            raw.clear();
                            raw.extend_from_slice(&hot[..len]);
                            if !budget.acquire(len as u64) || tx.send((i, raw, true)).is_err() {
                                break; // the packer stopped on an error; it reports it
                            }
                        }
                    } else {
                        // Too big to keep here: the pool checks whether it is a copy, and packs it if not.
                        if !budget.acquire(len as u64) {
                            break; // the packer stopped on an error; it reports it
                        }
                        let mut raw = vec![0; len];
                        r.read_exact(&mut raw).map_err(|_| "Truncated MIDI file")?;
                        if tx.send((i, raw, false)).is_err() {
                            break; // the packer stopped on an error; it reports it
                        }
                    }
                    // Identical tracks may follow without their bytes being supplied.
                    let extra = r.extra_copies(start, file_bytes);
                    placed.push((start, i, len as u64));
                    if extra > 0 {
                        file_bytes += extra * (8 + len as u64);
                        repeats.push((i, extra));
                        progress.track_done(len as u64, extra, 0); // (their notes are counted at the end)
                    }
                    i += 1 + extra as usize;
                }
                for (start, extra) in late {
                    let Ok(at) = placed.binary_search_by_key(&start, |p| p.0) else { continue };
                    let (_, track, len) = placed[at];
                    file_bytes += extra * (8 + len);
                    match repeats.iter_mut().find(|r| r.0 == track) {
                        Some(r) => r.1 += extra,
                        None => repeats.push((track, extra)),
                    }
                    progress.track_done(len, extra, 0);
                }
                Ok((own, copies))
            })();
            drop(tx);
            // (Not when what is read stopped making sense: the reason may be damage further up,
            // which the giant tracks' threads are about to find.)
            if progress.cancelled.load(std::sync::atomic::Ordering::Relaxed) { budget.close(); }
            let cut: Vec<_> = cutters.into_iter().map(|c| c.join().unwrap_or_else(|_| Err("Cutting thread panicked".into()))).collect();
            (read_result, packer.join().unwrap_or_else(|_| Err("Packing thread panicked".into())), cut)
        }));
        progress.add(0)?; // (if it was cancelled, that is why)
        let mut packed = packed?;
        // The first track that failed says why; the others only that they were stopped. (What the
        // reader found wrong comes after all of them in the file.)
        let stopped = |t: &&Result<_, ParseError>| t.as_ref().is_err_and(|e| e.0 == cut::STOPPED);
        if let Some(Err(e)) = cut.iter().find(|t| t.is_err() && !stopped(t)) {
            return Err(e.0.clone().into());
        }
        let (mut read_own, read_copies) = read_result?;
        read_own.extend(cut.into_iter().collect::<Result<Vec<_>, _>>()?);
        packed.extend(read_copies.into_iter().map(|(i, first)| (i, Packed::CopyOf(first))));
        let own: HashMap<usize, usize> = packed.iter().enumerate()
            .filter_map(|(at, (i, p))| matches!(p, Packed::Own(_)).then_some((*i, at))).collect();
        let copy = |first: usize| match &packed[own[&first]].1 {
            Packed::Own(t) => PackedTrack { same_as: Some(first as u32), stats: t.stats, refs: Vec::new(), logical_bytes: t.logical_bytes,
                tempos: t.tempos.clone(), end_tick: t.end_tick, note_count: t.note_count, pitch_range: t.pitch_range, channels: t.channels },
            Packed::CopyOf(_) => unreachable!(),
        };
        let mut copies: Vec<(usize, PackedTrack)> = packed.iter()
            .filter_map(|(i, p)| match p { Packed::CopyOf(first) => Some((*i, copy(*first))), Packed::Own(_) => None }).collect();
        let mut packed: Vec<(usize, PackedTrack)> = packed.into_iter()
            .filter_map(|(i, p)| match p { Packed::Own(t) => Some((i, t)), Packed::CopyOf(_) => None }).collect();
        packed.append(&mut copies);
        packed.extend(read_own);
        packed.sort_unstable_by_key(|(i, _)| *i);
        let packed: Vec<(u32, u64, PackedTrack)> = packed
            .into_iter()
            .map(|(i, t)| {
                let extra = repeats.iter().find(|r| r.0 == i).map_or(0, |r| r.1);
                (i as u32, 1 + extra, t)
            })
            .collect();
        // (a header can undercount: the last track read says how many there were)
        let tracks = packed.last().map_or(0, |(i, copies, _)| (*i as u64 + copies) as usize).max(num_tracks as usize);
        Ok(Self::assemble_with(division, tracks, packed, dedup, file_bytes, parse_start.elapsed()).with_smpte_tempo(&hdr))
    }

    /// A MIDI given as its tracks' data (what follows each "MTrk" and length), each read
    /// to its end; the tracks are packed in parallel, in this order.
    pub(crate) fn from_tracks<R: Read + Send>(division: u16, tracks: Vec<R>, vel_levels: u8, progress: &Progress) -> Result<Self, ParseError> {
        struct Counted<R>(R, u64);
        impl<R: Read> Read for Counted<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(buf)?;
                self.1 += n as u64;
                Ok(n)
            }
        }
        progress.tracks_total.store(tracks.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let parse_start = std::time::Instant::now();
        let dedup = Dedup::new();
        let packed: Vec<(PackedTrack, u64)> = tracks
            .into_par_iter()
            .map_init(
                || (vec![0u8; WINDOW], Scratch::default()),
                |(window, scratch), r| {
                    let mut input = Input::to_end(window, Counted(r, 0));
                    let t = pack_track(&mut input, vel_levels, scratch, &dedup, None)?;
                    let len = input.src.1;
                    scratch.trim();
                    progress.track_done(len, 1, t.note_count);
                    Ok((t, len))
                },
            )
            .collect::<Result<_, ParseError>>()?;
        let file_bytes = 14 + packed.iter().map(|(_, len)| 8 + len).sum::<u64>();
        let packed = packed.into_iter().map(|(t, _)| vec![t]);
        Ok(Self::assemble(division, packed, dedup, file_bytes, parse_start.elapsed()))
    }

    /// With an SMPTE division the speed is fixed: the tempo events are ignored.
    fn with_smpte_tempo(mut self, hdr: &[u8; 14]) -> Self {
        if let Some(tempo) = smpte_tempo(hdr) {
            self.tempos = std::sync::Arc::new([(0, tempo)].into_iter().collect());
        }
        self
    }

    fn assemble(
        division: u16,
        packed_in: impl IntoIterator<Item = Vec<PackedTrack>>,
        dedup: Dedup,
        file_bytes: u64,
        parse_time: std::time::Duration,
    ) -> Self {
        let mut source_tracks = 0;
        let mut packed: Vec<(u32, u64, PackedTrack)> = Vec::new();
        for (i, tracks) in packed_in.into_iter().enumerate() {
            source_tracks = i + 1;
            packed.extend(tracks.into_iter().map(|t| (i as u32, 1, t)));
        }
        Self::assemble_with(division, source_tracks, packed, dedup, file_bytes, parse_time)
    }

    /// `packed`: (track of the file, how many identical tracks it stands for, track).
    fn assemble_with(
        division: u16,
        source_tracks: usize,
        mut packed: Vec<(u32, u64, PackedTrack)>,
        dedup: Dedup,
        file_bytes: u64,
        parse_time: std::time::Duration,
    ) -> Self {
        let (store, chunks) = dedup.finish(packed.iter_mut().map(|(_, _, t)| &mut t.refs));
        // One list per distinct track; copies take their original's.
        let mut lists: std::collections::HashSet<std::sync::Arc<[u32]>> = Default::default();
        let mut by_origin = HashMap::new();
        let mut shared: Vec<Option<std::sync::Arc<[u32]>>> = packed.iter_mut().map(|(origin, _, t)| {
            if t.same_as.is_some() { return None; }
            let list = match lists.get(&t.refs[..]) {
                Some(list) => list.clone(),
                None => { let list: std::sync::Arc<[u32]> = std::mem::take(&mut t.refs).into(); lists.insert(list.clone()); list }
            };
            by_origin.insert(*origin, list.clone());
            Some(list)
        }).collect();
        for (list, (_, _, t)) in shared.iter_mut().zip(&packed) {
            if let Some(origin) = t.same_as { *list = Some(by_origin[&origin].clone()); }
        }
        drop((lists, by_origin));
        let mut file = MidiFile {
            division,
            tracks: Vec::new(),
            track_origin: Vec::new(),
            track_copies: Vec::new(),
            source_tracks,
            note_tracks: 0,
            channels_used: 0,
            chunks,
            store,
            logical_bytes: 0,
            tempos: Default::default(),
            end_tick: 0,
            note_count: 0,
            pitch_range: None,
            file_bytes,
            parse_time,
            source: None,
            pack_stats: PackStats::default(),
        };
        let (mut last_with_notes, mut tempos) = (None, Vec::new());
        for ((origin, copies, t), list) in packed.into_iter().zip(shared) {
            // (a track split by channel is several packed tracks in a row)
            if t.note_count > 0 && last_with_notes != Some(origin) {
                last_with_notes = Some(origin);
                file.note_tracks += copies as usize;
            }
            file.track_origin.push(origin);
            file.track_copies.push(copies);
            file.end_tick = file.end_tick.max(t.end_tick);
            file.note_count += t.note_count * copies;
            file.pitch_range = match (file.pitch_range, t.pitch_range) {
                (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
                (a, b) => a.or(b),
            };
            file.channels_used |= t.channels;
            file.pack_stats.add(&t.stats);
            tempos.push(t.tempos);
            file.logical_bytes += t.logical_bytes * copies;
            file.tracks.push(list.expect("every track has its list"));
        }
        file.tempos = std::sync::Arc::new(Tempos::merged(tempos));
        file
    }
}

/// An SMPTE division counts ticks per frame at a frame rate, not per quarter note. It is
/// read as `fps * ticks per frame` ticks per quarter (`parse_header`) and the tempo that
/// makes a quarter a second (29.97 fps is `-29`, in drop-frame time).
fn smpte_tempo(hdr: &[u8; 14]) -> Option<u32> {
    if hdr[12] & 0x80 == 0 {
        return None;
    }
    let fps = (hdr[12] as i8).unsigned_abs() as u64;
    Some(if fps == 29 { (1_000_000u64 * 29 * 100 / 2997) as u32 } else { 1_000_000 })
}

/// Validate an MThd header; returns (track count, ticks per quarter).
fn parse_header(hdr: &[u8; 14]) -> Result<(u16, u16), ParseError> {
    if hdr[4..8] != [0, 0, 0, 6] {
        return Err("Invalid MIDI header length (not 6)".into());
    }
    let num_tracks = u16::from_be_bytes([hdr[10], hdr[11]]);
    let division = u16::from_be_bytes([hdr[12], hdr[13]]);
    if smpte_tempo(hdr).is_some() {
        let ticks = (hdr[12] as i8).unsigned_abs() as u16 * hdr[13] as u16;
        if ticks == 0 {
            return Err("Invalid SMPTE time division (0 ticks per second)".into());
        }
        return Ok((num_tracks, ticks));
    }
    if division == 0 {
        return Err("Invalid time division (0 ticks per quarter)".into());
    }
    Ok((num_tracks, division))
}

// ------------------------------------------------------------------
// Per-track packing
// ------------------------------------------------------------------

#[derive(Default)]
struct PackedTrack {
    /// An exact copy of the file's track with this index (packed once): `refs` is left empty
    /// and the original's are shared (see `assemble_with`).
    same_as: Option<u32>,
    stats: PackStats,
    /// Chunk ids from `Dedup::insert` (remapped by `assemble`).
    refs: Vec<u32>,
    logical_bytes: u64,
    tempos: Tempos,
    end_tick: u64,
    note_count: u64,
    pitch_range: Option<(u8, u8)>,
    channels: u16,
}

enum RawEvent<'a> {
    Channel { status: u8, d1: u8, d2: u8 },
    Tempo(u32),
    /// Status (0xF0 or 0xF7) and payload; only for payloads up to `MAX_SYSEX`.
    SysEx(u8, &'a [u8]),
    /// An event that isn't kept (text, other metas, empty or oversized SysEx): its payload's length.
    Skipped(usize),
}

/// What it takes to go on reading a track in its middle, between two events.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct WalkState {
    /// Tick of the last event read.
    tick: u64,
    running: u8,
}

/// Caps raw track bytes held in memory at once while loading (a single larger track
/// is still let through on its own).
struct ByteBudget {
    limit: u64,
    /// Bytes in use, and whether the consumer has stopped (then nobody waits).
    used: std::sync::Mutex<(u64, bool)>,
    freed: std::sync::Condvar,
}

impl ByteBudget {
    fn new(limit: u64) -> Self {
        Self { limit, used: Default::default(), freed: Default::default() }
    }

    /// Wait until `n` more bytes fit; false if the budget was closed meanwhile.
    fn acquire(&self, n: u64) -> bool {
        let mut used = self.used.lock().unwrap();
        while !used.1 && used.0 > 0 && used.0 + n > self.limit {
            used = self.freed.wait(used).unwrap();
        }
        used.0 += n;
        !used.1
    }

    fn release(&self, n: u64) {
        self.used.lock().unwrap().0 -= n;
        self.freed.notify_all();
    }

    fn is_closed(&self) -> bool {
        self.used.lock().unwrap().1
    }

    /// The consumer is done (e.g. stopped on an error): wake and fail any waiter.
    fn close(&self) {
        self.used.lock().unwrap().1 = true;
        self.freed.notify_all();
    }
}

/// Stores each distinct chunk once while tracks are packed in parallel. Sharded by
/// hash, so threads rarely wait on each other; a hash match is only shared after the
/// bytes compare equal, so a collision just stores a duplicate.
struct Dedup {
    shards: Vec<std::sync::Mutex<Shard>>,
}

/// The index is keyed by hashes that are already well mixed.
#[derive(Default)]
struct Passthrough(u64);

impl std::hash::Hasher for Passthrough {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("only u64 keys")
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

/// A fast hash of a chunk, 8 bytes at a time (a collision only costs a duplicate chunk).
fn hash_chunk(chunk: &[u8]) -> u64 {
    let mut h = 0x9E37_79B9_7F4A_7C15 ^ chunk.len() as u64;
    let mut words = chunk.chunks_exact(8);
    for w in &mut words {
        h = (h ^ u64::from_le_bytes(w.try_into().unwrap())).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        h ^= h >> 32;
    }
    let tail = words.remainder().iter().rev().fold(0u64, |t, &b| t << 8 | b as u64);
    h = (h ^ tail).wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    h ^ h >> 29
}

#[derive(Default)]
struct Shard {
    index: std::collections::HashMap<u64, u32, std::hash::BuildHasherDefault<Passthrough>>,
    chunks: Vec<Chunk>,
    bytes: Vec<u8>,
}

impl Dedup {
    const SHARD_BITS: u32 = 6;

    fn new() -> Self {
        Self {
            shards: (0..1 << Self::SHARD_BITS).map(|_| Default::default()).collect(),
        }
    }

    /// Id of `chunk` (stored if new): its index in its shard, and the shard.
    fn insert(&self, chunk: &[u8]) -> u32 {
        let hash = hash_chunk(chunk);
        let s = (hash & ((1 << Self::SHARD_BITS) - 1)) as usize;
        let id = |local: u32| local << Self::SHARD_BITS | s as u32;
        let mut shard = self.shards[s].lock().unwrap();
        if let Some(&local) = shard.index.get(&hash) {
            let c = shard.chunks[local as usize];
            if &shard.bytes[c.start as usize..c.start as usize + c.len as usize] == chunk {
                return id(local);
            }
        }
        let local = shard.chunks.len() as u32;
        assert!(local < 1 << (32 - Self::SHARD_BITS), "too many distinct chunks");
        let start = shard.bytes.len() as u64;
        shard.bytes.extend_from_slice(chunk);
        shard.chunks.push(Chunk { start, len: chunk.len() as u32 });
        shard.index.entry(hash).or_insert(local);
        id(local)
    }

    /// Build the final store and chunk table by appending the shards one after another,
    /// freeing each as it's copied: peak memory is the packed size plus one shard, not
    /// twice the packed size. Rewrites `tracks`' ids into table indices.
    fn finish<'a>(self, tracks: impl Iterator<Item = &'a mut Vec<u32>>) -> (Vec<u8>, Vec<Chunk>) {
        let mut shards: Vec<Shard> = self.shards.into_iter().map(|m| m.into_inner().unwrap()).collect();
        // Only needed while inserting.
        for s in &mut shards {
            s.index = Default::default();
        }
        let mut store = Vec::with_capacity(shards.iter().map(|s| s.bytes.len()).sum());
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
        for refs in tracks {
            for id in refs.iter_mut() {
                let (s, local) = ((*id & ((1 << Self::SHARD_BITS) - 1)) as usize, *id >> Self::SHARD_BITS);
                *id = first[s] + local;
            }
        }
        (store, chunks)
    }
}

/// Random table for the gear rolling hash that picks chunk boundaries.
const GEAR: [u64; 256] = {
    let mut t = [0u64; 256];
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut i = 0;
    while i < 256 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        t[i] = x;
        i += 1;
    }
    t
};

/// Per-thread buffers reused from track to track, so packing doesn't hammer the
/// allocator (which scales badly across threads).
#[derive(Default)]
struct Scratch {
    /// Events whose record can't be written yet (see `pack_track`).
    queue: std::collections::VecDeque<Pending>,
}

impl Scratch {
    /// Drop a queue that long notes blew up, instead of keeping that capacity on every thread
    /// for the rest of the load.
    fn trim(&mut self) {
        if self.queue.capacity() > 1 << 16 {
            self.queue = Default::default();
        }
    }
}

/// An event waiting for its record to be written. A note's record needs its duration,
/// so it waits for the matching note-off; everything behind it waits too, to keep order.
#[derive(Clone, Copy)]
struct Pending {
    /// The low 40 bits of its tick, in two parts so that an event takes 16 bytes (millions can
    /// wait). Only differences between ticks are used, so a song may be any length.
    // ponytail: a silence of 2^40 ticks in one track (38 minutes at 60 million BPM and 480
    // ticks per quarter) comes out short; an event for the time alone would fix it.
    tick: u32,
    tick_high: u8,
    status: u8,
    d1: u8,
    d2: u8,
    /// Note-on: its length in ticks + 1, `OPEN` until (unless) its note-off arrives.
    /// SysEx: its payload's length.
    dur: u32,
    /// Note-on: sequence number of the next open note on the same channel+key.
    /// SysEx: its payload's offset in the sequencer's arena.
    next: u32,
}

const OPEN: u32 = u32::MAX;

impl Pending {
    const TICK_MASK: u64 = (1 << 40) - 1;

    fn new(tick: u64, dur: u32, next: u32, status: u8, d1: u8, d2: u8) -> Self {
        Pending { tick: tick as u32, tick_high: (tick >> 32) as u8, status, d1, d2, dur, next }
    }

    /// A note without an end so far.
    #[inline]
    fn is_open(&self) -> bool {
        self.dur == OPEN
    }

    /// Its channel and key: channel * 256 + key.
    #[inline]
    fn slot(&self) -> usize {
        (self.status as usize & 0x0F) << 8 | self.d1 as usize
    }

    #[inline]
    fn low_tick(&self) -> u64 {
        self.tick as u64 | (self.tick_high as u64) << 32
    }

    /// Ticks from `from` to this event, which is not before it.
    #[inline]
    fn since(&self, from: u64) -> u64 {
        self.low_tick().wrapping_sub(from) & Self::TICK_MASK
    }

    /// The note ends at `tick`.
    // ponytail: a note longer than 32 bits of ticks (9 s at 60 million BPM, weeks at a sane
    // tempo) ends there; 64-bit lengths would make every note bigger while playing.
    #[inline]
    fn close(&mut self, tick: u64) {
        let len = tick.wrapping_sub(self.low_tick()) & Self::TICK_MASK;
        self.dur = len.min(OPEN as u64 - 2) as u32 + 1;
    }
}

/// Longest SysEx payload kept (longer ones are dropped), and the most payload bytes
/// held back at once behind open notes.
const MAX_SYSEX: usize = 1 << 16;
const MAX_SYSEX_PENDING: usize = 64 << 20;

/// Most events held back behind open notes (16 bytes each). A longer wait than this ends
/// the oldest open note early, so a note that never ends can't use all the memory.
const MAX_PENDING: usize = 1 << 24;

/// Window size for reading a track (at least `Input::MIN_WINDOW`): one for each thread, which
/// should fit its cache.
const WINDOW: usize = 1 << 18;

/// Tracks at least this big may be split by channel (see `pack_track_split`), if their
/// first `SNIFF` bytes show their channels all in use. Events go to a channel's thread
/// in batches of `SPLIT_BATCH`.
const SPLIT_MIN: usize = 32 << 20;
/// Fewer threads than this don't gain from splitting tracks.
const SPLIT_THREADS: usize = 4;
const SNIFF: usize = 2 << 20;
const SPLIT_BATCH: usize = 16384;

/// Streams with a track bigger than this pack it on the reading thread, straight off the
/// stream, instead of reading it into memory whole and handing it to the pool. (Packing there
/// stalls the decompressor feeding every other track, so only giant tracks do.)
const POOLED_MAX: usize = 256 << 20;

/// Most raw bytes held at once while tracks wait to be packed (see `ByteBudget`).
const LOADING_MAX: u64 = 256 << 20;

/// Most blocks (of `cut::BLOCK`) of giant tracks unpacked ahead of the threads that cut them: an
/// xz comes in bursts, as its parts are unpacked side by side, and those threads should not run dry.
const BLOCKS_AHEAD: usize = 96;

/// Track buffers up to this size are kept for the next track read (see `parse_stream_with`).
const REUSED_MAX: usize = 16 << 20;

/// Tracks up to this size are checked for being copies on the reading thread, in one buffer it
/// keeps reusing (so it stays in the CPU's cache); bigger ones by the pool.
const HOT_MAX: usize = 8 << 20;

/// A track the pool packed, or an exact copy of the track `CopyOf` (packed once).
enum Packed {
    Own(PackedTrack),
    CopyOf(usize),
}

/// A track's raw bytes as a key for spotting copies: length and two independent 64-bit hashes
/// (a false match among a song's tracks is then far less likely than a RAM fault).
fn raw_key(raw: &[u8]) -> (u64, u64, usize) {
    // Four independent lanes keep the multipliers busy: the reading thread hashes every track.
    const M: [u64; 4] = [0xFF51_AFD7_ED55_8CCD, 0xC4CE_B9FE_1A85_EC53, 0x9FB2_1C65_1E98_DF25, 0xD6E8_FEB8_6659_FD93];
    let mut h = [0x9E37_79B9_7F4A_7C15u64, 0xD6E8_FEB8_6659_FD93, 0x2545_F491_4F6C_DD1D, 0x94D0_49BB_1331_11EB];
    let mut words = raw.chunks_exact(32);
    for w in &mut words {
        for k in 0..4 {
            h[k] = (h[k] ^ u64::from_le_bytes(w[k * 8..k * 8 + 8].try_into().unwrap())).wrapping_mul(M[k]).rotate_left(29 + k as u32);
        }
    }
    for &byte in words.remainder() { h[0] = (h[0] ^ byte as u64).wrapping_mul(0x100_0000_01B3); h[1] = (h[1] ^ h[0]).rotate_left(7); }
    let mix = |x: u64, y: u64| (x ^ y.rotate_left(23)).wrapping_mul(M[0]) ^ (x >> 31);
    (mix(mix(h[0], h[1]), h[2]), mix(mix(h[3], h[2]), h[1] ^ h[0].rotate_left(11)), raw.len())
}

/// `Input::left` for a track whose length isn't known: it ends where its source does.
const UNSIZED: usize = usize::MAX;

/// One track's bytes, read through a window that refills from `src`, so the track never
/// has to be in memory whole.
struct Input<'a, R> {
    buf: &'a mut [u8],
    pos: usize,
    end: usize,
    /// Track bytes not yet read from `src`.
    left: usize,
    src: R,
}

impl<'a> Input<'a, std::io::Empty> {
    /// A track that is all in `buf` already.
    fn whole(buf: &'a mut [u8]) -> Self {
        let end = buf.len();
        Input { buf, pos: 0, end, left: 0, src: std::io::empty() }
    }
}

impl<'a, R: Read> Input<'a, R> {
    /// The biggest `window(n)` asked for.
    const MIN_WINDOW: usize = 16;

    /// A track of `len` bytes to come from `src`, read through `buf`.
    fn streaming(buf: &'a mut [u8], src: R, len: usize) -> Self {
        assert!(buf.len() >= Self::MIN_WINDOW);
        Input { buf, pos: 0, end: 0, left: len, src }
    }

    /// A track that is all of `src`, however long, read through `buf`.
    fn to_end(buf: &'a mut [u8], src: R) -> Self {
        Self::streaming(buf, src, UNSIZED)
    }

    /// How many bytes of the track are not read yet (of a track whose length is known).
    fn remaining(&self) -> usize {
        self.end - self.pos + self.left
    }

    /// The unread bytes: at least `n` of them unless the track ends first.
    #[inline]
    fn window(&mut self, n: usize) -> Result<&[u8], ParseError> {
        if self.end - self.pos < n && self.left > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
            self.end -= self.pos;
            self.pos = 0;
            let want = self.left.min(self.buf.len() - self.end);
            if self.left == UNSIZED {
                let mut got = 0;
                while got < want {
                    match self.src.read(&mut self.buf[self.end + got..self.end + want])? {
                        0 => {
                            self.left = 0;
                            break;
                        }
                        n => got += n,
                    }
                }
                self.end += got;
            } else {
                self.src.read_exact(&mut self.buf[self.end..self.end + want])?;
                self.end += want;
                self.left -= want;
            }
        }
        Ok(&self.buf[self.pos..self.end])
    }

    /// Skip `n` bytes; false if the track ends first.
    fn skip(&mut self, n: usize) -> Result<bool, ParseError> {
        let have = self.end - self.pos;
        if n <= have {
            self.pos += n;
            return Ok(true);
        }
        let more = n - have;
        if more > self.left {
            return Ok(false);
        }
        self.pos = self.end;
        let skipped = std::io::copy(&mut (&mut self.src).take(more as u64), &mut std::io::sink())?;
        if self.left != UNSIZED {
            self.left -= more;
        }
        Ok(skipped == more as u64)
    }
}

/// Reads a range of a file by position, counting bytes into `progress`.
struct FileAt<'a> {
    file: &'a File,
    offset: u64,
    progress: &'a Progress,
}

impl Read for FileAt<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(windows)]
        use std::os::windows::fs::FileExt;
        #[cfg(unix)]
        use std::os::unix::fs::FileExt;
        #[cfg(windows)]
        let n = self.file.seek_read(buf, self.offset)?;
        #[cfg(unix)]
        let n = self.file.read_at(buf, self.offset)?;
        self.offset += n as u64;
        self.progress.add(n as u64)?;
        Ok(n)
    }
}

/// Writes records and cuts them into chunks as it goes, so only the current chunk is held.
struct Packer<'a> {
    dedup: &'a Dedup,
    vel_levels: u8,
    /// The chunk being written.
    data: Vec<u8>,
    /// Finished chunks (ids from `Dedup::insert`).
    refs: Vec<u32>,
    logical_bytes: u64,
    stats: PackStats,
    last_tick: u64,
    running: u8,
    running_vel: u8,
    running_dur: u32,
    /// Gear hash of the chunk so far.
    hash: u64,
}

impl<'a> Packer<'a> {
    fn new(dedup: &'a Dedup, vel_levels: u8) -> Self {
        Packer {
            dedup,
            vel_levels,
            data: Vec::new(),
            refs: Vec::new(),
            logical_bytes: 0,
            stats: PackStats::default(),
            last_tick: 0,
            running: 0,
            running_vel: 0,
            running_dur: 0,
            hash: 0,
        }
    }

    /// Start in the middle of a track, after a record at `last_tick`: nothing else is known of
    /// what came before, so whatever comes next is spelled out (no record has these values).
    fn start_after(&mut self, last_tick: u64) {
        (self.last_tick, self.running, self.running_vel, self.running_dur) = (last_tick, 0, 0xFF, u32::MAX);
    }

    fn into_track(self, seq: &Sequencer, tempos: Tempos, end_tick: u64) -> PackedTrack {
        PackedTrack {
            same_as: None,
            stats: self.stats,
            refs: self.refs,
            logical_bytes: self.logical_bytes,
            tempos,
            end_tick,
            note_count: seq.note_count,
            pitch_range: seq.pitch_range,
            channels: seq.channels,
        }
    }

    /// Write the record for `p` (its duration, if it's a note, is final).
    fn emit(&mut self, p: &Pending, payload: &[u8]) {
        let data = &mut self.data;
        let delta = p.since(self.last_tick);
        self.last_tick += delta;
        let delta = delta << 2;
        let start = data.len();
        if p.status & 0xF0 == 0xF0 {
            let payload = &payload[p.next as usize..][..p.dur as usize];
            put_vlv(data, delta);
            data.push(p.status); // always: a length byte could pass for data
            self.running = p.status;
            put_vlv(data, payload.len() as u64);
            data.extend_from_slice(payload);
            self.stats.other_bytes += (data.len() - start) as u64;
            return self.cut_after(start);
        }
        if p.status & 0xF0 != 0x90 {
            put_vlv(data, delta);
            if p.status != self.running {
                data.push(p.status);
                self.running = p.status;
            }
            data.push(p.d1);
            if !matches!(p.status & 0xF0, 0xC0 | 0xD0) {
                data.push(p.d2);
            }
            self.stats.other_bytes += (data.len() - start) as u64;
            return self.cut_after(start);
        }

        let vel = quantize_velocity(p.d2, self.vel_levels);
        let dur = if p.is_open() { 0 } else { p.dur };
        let new_vel = vel != self.running_vel;
        let new_dur = dur != self.running_dur;
        put_vlv(data, delta | new_vel as u64 | (new_dur as u64) << 1);
        let long_delta = data.len() - start > 1;
        // A key from 128 up (a 256-key file) is stored as status 0x8n and key - 128: the
        // high bit of the key byte tells a status byte from data. Note-offs are never
        // stored, so 0x8n is free here.
        let status = if p.d1 >= 128 { p.status & 0x0F | 0x80 } else { p.status };
        let new_status = status != self.running;
        if new_status {
            data.push(status);
            self.running = status;
        }
        data.push(p.d1 & 0x7F);
        if new_vel {
            data.push(vel);
            self.running_vel = vel;
        }
        if new_dur {
            let before = data.len();
            put_vlv(data, dur as u64);
            self.stats.duration_bytes += (data.len() - before) as u64;
            self.running_dur = dur;
        }
        let s = &mut self.stats;
        s.notes += 1;
        s.new_velocity += new_vel as u64;
        s.new_duration += new_dur as u64;
        s.long_delta += long_delta as u64;
        s.status_byte += new_status as u64;
        s.two_byte += (data.len() - start == 2) as u64;
        self.cut_after(start);
    }

    /// Chunk boundaries: after a record, where the rolling hash of the last bytes is 0, but not
    /// before `MIN` bytes. Past `SOFT` bytes, more and more hashes will do, and any at twice
    /// that. (A passage that repeats often has no 0. Cutting it at a fixed length instead put
    /// the boundaries anywhere in it, and the same passage was stored many times over.)
    fn cut_after(&mut self, record_start: usize) {
        const MASK: u64 = (1 << 8) - 1;
        const MIN: usize = 64;
        const SOFT: usize = 512;
        for &b in &self.data[record_start..] {
            self.hash = (self.hash << 1).wrapping_add(GEAR[b as usize]);
        }
        let len = self.data.len();
        if len >= MIN && self.hash & MASK <= (len.saturating_sub(SOFT) / 2) as u64 {
            self.flush();
        }
    }

    /// Store the current chunk, if any.
    fn flush(&mut self) {
        if !self.data.is_empty() {
            self.logical_bytes += self.data.len() as u64;
            self.refs.push(self.dedup.insert(&self.data));
            self.data.clear();
        }
        self.hash = 0;
    }
}

/// Pack one MTrk payload in a single pass. Records are written in event order, but a
/// note's record needs its duration, which is only known at its note-off (FIFO per
/// channel+key). So events wait in a queue until nothing in front of them is waiting:
/// memory use follows how many notes are held at once, not the length of the track.
/// (A note that is never released holds up everything after it until the track ends.)
///
/// Sequencing events (`Sequencer`) and writing their records (`Packer`) are separate
/// stages. Running them on two threads was tried: about 1.7x slower, not faster
/// (batches handed over a channel; cause not found). `pack_track_split` instead gives
/// each channel its own thread.
/// For the benchmark: pack one track's body on this thread; how many notes it held.
pub fn bench_pack(raw: &mut [u8]) -> u64 {
    let (dedup, mut scratch) = (Dedup::new(), Scratch::default());
    pack_track(&mut Input::whole(raw), 127, &mut scratch, &dedup, None).map_or(0, |t| t.note_count)
}

fn pack_track<R: Read>(
    input: &mut Input<R>,
    vel_levels: u8,
    scratch: &mut Scratch,
    dedup: &Dedup,
    live: Option<&std::sync::atomic::AtomicU64>,
) -> Result<PackedTrack, ParseError> {
    let mut out = Packer::new(dedup, vel_levels);
    let mut seq = Sequencer::new(&mut scratch.queue);
    let mut tempos = Tempos::default();
    // The notes found so far are published every so many events, not every note.
    let mut since = 0u32;
    let mut at = WalkState::default();
    walk_raw_track(input, &mut at, |tick, ev| {
        match ev {
            RawEvent::Channel { status, d1, d2 } => {
                seq.event(tick, status, d1, d2, &mut |p, x| out.emit(p, x));
                since += 1;
                if since >= 1 << 20 {
                    since = 0;
                    if let Some(l) = live {
                        l.store(seq.note_count, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            RawEvent::Tempo(t) => tempos.push(tick, t),
            RawEvent::SysEx(status, bytes) => seq.sysex(tick, status, bytes, &mut |p, x| out.emit(p, x)),
            RawEvent::Skipped(_) => {}
        }
        true
    })?;
    seq.finish(&mut |p, x| out.emit(p, x));
    out.flush();
    Ok(out.into_track(&seq, tempos, at.tick))
}

/// Events sent to a channel's thread by `pack_track_split`: the low 32 bits of the tick, and
/// status | d1 << 8 | d2 << 16 | the next 8 bits of the tick << 24 (`Pending` keeps no more).
type Event = [u32; 2];

/// Like `pack_track`, but one thread per channel in use: this thread reads the events
/// and deals them out in batches of `batch`, and each channel's thread pairs and packs
/// its own. Each channel becomes a track of its own (in channel order, the first
/// carrying the tempo changes). Events of different channels don't affect each other,
/// so playback is the same, but their order within a tick is by channel.
fn pack_track_split<R: Read>(
    input: &mut Input<R>,
    vel_levels: u8,
    dedup: &Dedup,
    batch: usize,
) -> Result<Vec<PackedTrack>, ParseError> {
    use crossbeam_channel::bounded;
    // Emptied batches come back for reuse (fresh memory costs page faults).
    let (spare_tx, spare_rx) = bounded::<Vec<Event>>(64);
    std::thread::scope(|s| {
        let spawn = || {
            let (tx, rx) = bounded::<Vec<Event>>(4);
            let spare_tx = spare_tx.clone();
            let handle = s.spawn(move || {
                let mut queue = Default::default();
                let mut out = Packer::new(dedup, vel_levels);
                let mut seq = Sequencer::new(&mut queue);
                for mut events in rx {
                    for &[low, w] in &events {
                        let tick = low as u64 | (w as u64 >> 24) << 32;
                        seq.event(tick, w as u8, (w >> 8) as u8, (w >> 16) as u8, &mut |p, x| out.emit(p, x));
                    }
                    events.clear();
                    let _ = spare_tx.try_send(events);
                }
                seq.finish(&mut |p, x| out.emit(p, x));
                out.flush();
                out.into_track(&seq, Tempos::default(), 0)
            });
            (tx, handle)
        };
        let mut workers: [Option<_>; 16] = std::array::from_fn(|_| None);
        let mut pending: [Vec<Event>; 16] = std::array::from_fn(|_| Vec::new());
        // `dyn` keeps this out of the per-event closure below: folded into it, it slows
        // this thread, which all the others wait for: a 500 MB file took half as long again to load.
        let deal: &mut dyn FnMut(usize, Vec<Event>) = &mut |ch, events| {
            let (tx, _) = workers[ch].get_or_insert_with(spawn);
            let _ = tx.send(events); // if the thread died, joining it reports why
        };
        let mut tempos = Tempos::default();
        let mut at = WalkState::default();
        let walked = walk_raw_track(input, &mut at, |tick, ev| {
            match ev {
                RawEvent::Channel { status, d1, d2 } => {
                    let ch = status as usize & 0x0F;
                    pending[ch].push([tick as u32, status as u32 | (d1 as u32) << 8 | (d2 as u32) << 16 | ((tick >> 32) as u32) << 24]);
                    if pending[ch].len() >= batch {
                        let fresh = spare_rx.try_recv().unwrap_or_default();
                        deal(ch, std::mem::replace(&mut pending[ch], fresh));
                    }
                }
                RawEvent::Tempo(t) => tempos.push(tick, t),
                RawEvent::SysEx(..) | RawEvent::Skipped(_) => {} // no channel to deal it to
            }
            true
        });
        for (ch, events) in pending.into_iter().enumerate() {
            if !events.is_empty() {
                deal(ch, events);
            }
        }
        // Dropping the senders ends the threads.
        let handles: Vec<_> = workers.into_iter().flatten().map(|(_, h)| h).collect();
        let tracks: Vec<_> = handles.into_iter().map(|h| h.join()).collect();
        walked?;
        let mut tracks = tracks
            .into_iter()
            .map(|t| t.map_err(|_| ParseError::from("Packing thread panicked")))
            .collect::<Result<Vec<_>, _>>()?;
        if tracks.is_empty() {
            tracks.push(PackedTrack::default());
        }
        tracks[0].tempos = tempos;
        for t in &mut tracks {
            t.end_tick = at.tick;
        }
        Ok(tracks)
    })
}

/// Whether a track's events are spread over channels enough (judging by what `input`
/// holds, the start of the track) for `pack_track_split` to pay off: no channel has
/// most of them.
fn spread_over_channels<R: Read>(input: &mut Input<R>) -> bool {
    let mut counts = [0u64; 16];
    // A track cut off mid-event is an error we don't care about here.
    let _ = walk_raw_track(input, &mut WalkState::default(), |_, ev| {
        if let RawEvent::Channel { status, .. } = ev {
            counts[status as usize & 0x0F] += 1;
        }
        true
    });
    let total: u64 = counts.iter().sum();
    total > 0 && counts.iter().max().copied().unwrap_or(0) * 10 <= total * 6
}

/// Pairs note-ons with their note-offs. Feed it a track's (or a channel's) events with
/// `event`, then `finish`; it calls `emit` for each record to write, in order, once its
/// duration is known.
struct Sequencer<'a> {
    queue: &'a mut std::collections::VecDeque<Pending>,
    /// Payloads of the SysEx events in `queue`; emptied when the queue is.
    arena: Vec<u8>,
    /// Open notes per channel+key: a FIFO as a linked list through `Pending::next`
    /// (head/tail sequence numbers; the queue's front is `base`).
    head: [u32; 16 * 256],
    tail: [u32; 16 * 256],
    base: u32,
    note_count: u64,
    pitch_range: Option<(u8, u8)>,
    /// Channels with note-ons, a bit each.
    channels: u16,
}

impl<'a> Sequencer<'a> {
    const NONE: u32 = u32::MAX;

    fn new(queue: &'a mut std::collections::VecDeque<Pending>) -> Self {
        queue.clear();
        Sequencer {
            queue,
            arena: Vec::new(),
            head: [Self::NONE; 16 * 256],
            tail: [Self::NONE; 16 * 256],
            base: 0,
            note_count: 0,
            pitch_range: None,
            channels: 0,
        }
    }

    #[inline]
    fn event(&mut self, tick: u64, status: u8, d1: u8, d2: u8, emit: &mut impl FnMut(&Pending, &[u8])) {
        const NONE: u32 = Sequencer::NONE;
        let slot = (status as usize & 0x0F) * 256 + d1 as usize;
        let mut p = Pending::new(tick, 0, NONE, status, d1, d2);
        match status & 0xF0 {
            0x90 if d2 > 0 => {
                let seq = self.base.wrapping_add(self.queue.len() as u32);
                p.dur = OPEN;
                match self.tail[slot] {
                    NONE => self.head[slot] = seq,
                    t => self.queue[t.wrapping_sub(self.base) as usize].next = seq,
                }
                self.tail[slot] = seq;
                self.queue.push_back(p);
                self.note_count += 1;
                self.channels |= 1 << (status & 0x0F);
                self.pitch_range = Some(match self.pitch_range {
                    Some((lo, hi)) => (lo.min(d1), hi.max(d1)),
                    None => (d1, d1),
                });
            }
            0x80 | 0x90 => {
                // Note-offs are folded into durations; one with nothing open is ignored.
                let seq = self.head[slot];
                if seq != NONE {
                    let note = &mut self.queue[seq.wrapping_sub(self.base) as usize];
                    note.close(tick);
                    self.head[slot] = note.next;
                    if note.next == NONE {
                        self.tail[slot] = NONE;
                    }
                }
            }
            _ => self.queue.push_back(p),
        }
        self.drain(tick, emit);
    }

    /// A SysEx event (`status` 0xF0 or 0xF7); empty and oversized payloads are dropped.
    fn sysex(&mut self, tick: u64, status: u8, payload: &[u8], emit: &mut impl FnMut(&Pending, &[u8])) {
        if payload.is_empty() || payload.len() > MAX_SYSEX || self.arena.len() + payload.len() > MAX_SYSEX_PENDING {
            return;
        }
        let next = self.arena.len() as u32;
        self.arena.extend_from_slice(payload);
        self.queue.push_back(Pending::new(tick, payload.len() as u32, next, status, 0, 0));
        self.drain(tick, emit);
    }

    /// Emit what's at the front of the queue and no longer waiting for a note-off.
    fn drain(&mut self, tick: u64, emit: &mut impl FnMut(&Pending, &[u8])) {
        while let Some(front) = self.queue.front() {
            if front.dur == OPEN {
                break; // an open note
            }
            emit(front, &self.arena);
            self.queue.pop_front();
            self.base = self.base.wrapping_add(1);
        }
        if self.queue.is_empty() {
            self.arena.clear();
        }
        if self.queue.len() > MAX_PENDING {
            self.release_oldest(tick, emit);
        }
    }

    /// Too many events are waiting behind open notes (a stuck note under billions of
    /// others would need gigabytes): the oldest open notes end now, as if released.
    #[cold]
    fn release_oldest(&mut self, tick: u64, emit: &mut impl FnMut(&Pending, &[u8])) {
        while self.queue.len() > MAX_PENDING {
            // (every queue entry before the first open note has been emitted)
            let Some(front) = self.queue.front_mut() else { return };
            front.close(tick);
            let slot = (front.status as usize & 0x0F) * 256 + front.d1 as usize;
            self.head[slot] = front.next;
            if front.next == Self::NONE {
                self.tail[slot] = Self::NONE;
            }
            while let Some(front) = self.queue.front() {
                if front.dur == OPEN {
                    break;
                }
                emit(front, &self.arena);
                self.queue.pop_front();
                self.base = self.base.wrapping_add(1);
            }
        }
        if self.queue.is_empty() {
            self.arena.clear();
        }
    }

    /// The track is over: notes still open were never released.
    fn finish(&mut self, emit: &mut impl FnMut(&Pending, &[u8])) {
        for p in self.queue.drain(..) {
            emit(&p, &self.arena);
        }
    }
}

/// A channel event's first data byte. Note events keep all 8 bits: 256-key files put keys
/// 128..255 there (after an explicit status byte). Everything else is 7-bit.
#[inline(always)]
fn data_byte(status: u8, b: u8) -> u8 {
    if status & 0xE0 == 0x80 { b } else { b & 0x7F }
}

/// Walk a track on from `at`, calling `f` for each event, until `f` returns false: then `input`
/// and `at` are right behind that event. Returns whether the track is over.
fn walk_raw_track<R: Read>(
    input: &mut Input<R>,
    at: &mut WalkState,
    mut f: impl FnMut(u64, RawEvent<'_>) -> bool,
) -> Result<bool, ParseError> {
    let WalkState { tick: mut abs_tick, running: mut running_status } = *at;
    let mut go_on = true;

    loop {
        if !go_on {
            *at = WalkState { tick: abs_tick, running: running_status };
            return Ok(false);
        }
        // Room for any event's fixed part: delta (4), status, type, length (4), tempo (3).
        let w = input.window(16)?;
        if w.is_empty() {
            *at = WalkState { tick: abs_tick, running: running_status };
            return Ok(true);
        }
        let len = w.len();

        // Fast path for the common case: channel events with a one-byte delta, all inside
        // the window. Anything else (meta, sysex, a long delta, the window running out)
        // is left for the general code below.
        let mut c = 0;
        while len - c >= 8 {
            let delta = w[c];
            if delta >= 0x80 {
                break;
            }
            let s = w[c + 1];
            let (status, at) = if s >= 0x80 { (s, c + 2) } else { (running_status, c + 1) };
            let d1 = data_byte(status, w[at]);
            let (d2, used) = match status & 0xF0 {
                0x80 | 0x90 | 0xA0 | 0xB0 | 0xE0 => (w[at + 1] & 0x7F, 2),
                0xC0 | 0xD0 => (0, 1),
                _ => break,
            };
            running_status = status;
            abs_tick = abs_tick.wrapping_add(delta as u64);
            go_on = f(abs_tick, RawEvent::Channel { status, d1, d2 });
            c = at + used;
            if !go_on {
                break;
            }
        }
        if c > 0 {
            input.pos += c;
            continue;
        }

        // 1) delta (VLV)
        let (delta, mut cursor) = read_vlv_from_buf(w)?;
        abs_tick = abs_tick.wrapping_add(delta as u64);

        if cursor >= len {
            return Err("Unexpected end of track while reading status/data".into());
        }

        // 2) status / running status (only channel messages set running status)
        let mut status = w[cursor];
        if status & 0x80 == 0 {
            status = running_status;
        } else {
            if status < 0xF0 {
                running_status = status;
            }
            cursor += 1;
        }

        // A payload to skip once the event's fixed part is consumed, and the error if
        // the track ends inside it.
        let mut skip = (0usize, "");
        let mut sysex = None;
        match status {
            0x80..=0xBF | 0xE0..=0xEF => {
                if cursor + 2 > len {
                    return Err("Unexpected end of track in 2-byte MIDI event".into());
                }
                let (d1, d2) = (data_byte(status, w[cursor]), w[cursor + 1] & 0x7F);
                go_on = f(abs_tick, RawEvent::Channel { status, d1, d2 });
                cursor += 2;
            }

            0xC0..=0xDF => {
                if cursor + 1 > len {
                    return Err("Unexpected end of track in 1-byte MIDI event".into());
                }
                let d1 = w[cursor] & 0x7F;
                go_on = f(abs_tick, RawEvent::Channel { status, d1, d2: 0 });
                cursor += 1;
            }

            // SysEx: kept up to `MAX_SYSEX` bytes, read once the length is consumed
            0xF0 | 0xF7 => {
                let (sy_len, sy_len_len) = read_vlv_from_buf(&w[cursor..])?;
                cursor += sy_len_len;
                skip = (sy_len as usize, "Unexpected end of track in sysex");
                if (1..=MAX_SYSEX).contains(&(sy_len as usize)) {
                    sysex = Some((status, sy_len as usize));
                } else {
                    go_on = f(abs_tick, RawEvent::Skipped(sy_len as usize));
                }
            }

            // Meta: only Set Tempo (0x51) is kept
            0xFF => {
                if cursor >= len {
                    return Err("Unexpected end of track in meta type".into());
                }
                let meta_type = w[cursor];
                cursor += 1;
                let (m_len, m_len_len) = read_vlv_from_buf(&w[cursor..])?;
                cursor += m_len_len;
                if meta_type == 0x51 && m_len >= 3 {
                    let d = w.get(cursor..cursor + 3).ok_or("Unexpected end of track in meta data")?;
                    go_on = f(abs_tick, RawEvent::Tempo(u32::from_be_bytes([0, d[0], d[1], d[2]])));
                } else {
                    go_on = f(abs_tick, RawEvent::Skipped(m_len as usize));
                }
                skip = (m_len as usize, "Unexpected end of track in meta data");
            }

            _ => {
                return Err(format!("Unknown MIDI status byte: 0x{:X}", status).into());
            }
        }
        input.pos += cursor;
        if let Some((status, n)) = sysex {
            let w = input.window(n)?;
            if w.len() >= n {
                go_on = f(abs_tick, RawEvent::SysEx(status, &w[..n]));
                input.pos += n;
            } else {
                // Longer than the window: gather it piece by piece.
                let mut bytes = Vec::with_capacity(n);
                while bytes.len() < n {
                    let w = input.window(1)?;
                    if w.is_empty() {
                        return Err(skip.1.into());
                    }
                    let take = w.len().min(n - bytes.len());
                    bytes.extend_from_slice(&w[..take]);
                    input.pos += take;
                }
                go_on = f(abs_tick, RawEvent::SysEx(status, &bytes));
            }
            continue;
        }
        if !input.skip(skip.0)? {
            return Err(skip.1.into());
        }
    }
}

// ------------------------------------------------------------------
// Buffer helpers (no I/O)
// ------------------------------------------------------------------

/// Fill `buf` from `file` at `offset` (positioned read; doesn't touch the file cursor).
fn read_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = file.seek_read(buf, offset)?;
        #[cfg(unix)]
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// Read a VLV from an in-memory slice. Returns (value, bytes_read).
fn read_vlv_from_buf(buf: &[u8]) -> Result<(u32, usize), ParseError> {
    let mut value: u32 = 0;
    for (i, &b) in buf.iter().enumerate().take(4) {
        value = (value << 7) | (b & 0x7F) as u32;
        if b & 0x80 == 0 {
            return Ok((value, i + 1));
        }
    }
    Err("Invalid VLV (more than 4 bytes)".into())
}

/// Map a velocity (1..=127) onto `levels` evenly sized buckets, each represented by
/// its loudest velocity. 127 levels (or more) keeps velocities exact.
fn quantize_velocity(vel: u8, levels: u8) -> u8 {
    if levels >= 127 || vel == 0 {
        return vel;
    }
    let (v, n) = (vel as u32, levels.max(1) as u32);
    let bucket = (v - 1) * n / 127;
    (((bucket + 1) * 127 - 1) / n + 1) as u8
}

/// Write a MIDI-style VLV (big-endian 7-bit groups, up to 10 bytes for a u64).
pub(crate) fn put_vlv(out: &mut Vec<u8>, v: u64) {
    if v < 0x80 {
        return out.push(v as u8);
    }
    let mut shift = 63;
    while shift > 0 && v >> shift == 0 {
        shift -= 7;
    }
    while shift > 0 {
        out.push(((v >> shift) & 0x7F) as u8 | 0x80);
        shift -= 7;
    }
    out.push((v & 0x7F) as u8);
}

/// Read a VLV written by `put_vlv`. Returns (value, position after it).
#[inline]
pub(crate) fn get_vlv(data: &[u8], mut pos: usize) -> (u64, usize) {
    let mut v = 0u64;
    loop {
        let b = data[pos];
        pos += 1;
        v = (v << 7) | (b & 0x7F) as u64;
        if b & 0x80 == 0 {
            return (v, pos);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_and_decodes_track() {
        let raw: &[u8] = &[
            0x00, 0x90, 60, 100, // C4 on @0
            0x0A, 60, 90, //        running status: second C4 on @10 (overlaps)
            0x00, 0xFF, 0x51, 0x03, 0x07, 0xA1, 0x20, // tempo @10
            0x0A, 0x80, 60, 64, //  off @20 -> ends the first C4 (FIFO)
            0x00, 0xB3, 7, 99, //   CC on channel 3 @20
            0x00, 0xC3, 5, //       program change @20
            0x0A, 0x90, 60, 0, //   on-vel-0 off @30 -> ends the second C4
            0x81, 0x00, 0x91, 67, 1, // G4 on ch 1 @158, never released
            0x00, 0xFF, 0x2F, 0x00, // end of track @158
        ];
        let m = pack_one(raw);
        assert_eq!(m.tempos.iter().collect::<Vec<_>>(), [(10, 500_000)]);
        assert_eq!((m.end_tick, m.note_count, m.pitch_range), (158, 3, Some((60, 67))));

        let mut r = TrackReader::default();
        let mut got = vec![];
        while let Some(tick) = r.peek_tick(m.track(0)) {
            let (t2, rec) = r.next(m.track(0)).unwrap();
            assert_eq!(tick, t2);
            got.push((t2, rec));
        }
        use Record::*;
        assert_eq!(
            got,
            [
                (0, Note { ch: 0, key: 60, vel: 100, dur: Some(20) }),
                (10, Note { ch: 0, key: 60, vel: 90, dur: Some(20) }),
                (20, Other { status: 0xB3, d1: 7, d2: 99 }),
                (20, Other { status: 0xC3, d1: 5, d2: 0 }),
                (158, Note { ch: 1, key: 67, vel: 1, dur: None }),
            ]
        );
        // 5 records in 21 bytes, vs 38 raw (the second C4 reuses the running duration)
        assert_eq!((m.logical_bytes, raw.len()), (21, 38));
    }

    #[test]
    fn vlv_roundtrip() {
        for v in [0, 1, 127, 128, 16_383, 16_384, 1 << 28, u32::MAX as u64, u64::MAX] {
            let mut b = vec![];
            put_vlv(&mut b, v);
            assert_eq!(get_vlv(&b, 0), (v, b.len()));
        }
    }

    #[test]
    fn running_velocity_and_duration() {
        // 4 notes, same velocity and length, 1 tick apart: after the first, 2 bytes each.
        let mut raw = vec![0x00, 0x90, 60, 100, 0x10, 60, 0];
        for k in 61..64 {
            raw.extend_from_slice(&[0x00, k, 100, 0x10, k, 0]);
        }
        let m = pack_one(&raw);
        // first note: delta+flags, status, key, vel, dur = 5 bytes; then key + delta = 2
        assert_eq!(m.logical_bytes, 5 + 3 * 2);
        let mut r = TrackReader::default();
        let mut keys = vec![];
        while let Some((_, rec)) = r.next(m.track(0)) {
            assert!(matches!(rec, Record::Note { vel: 100, dur: Some(16), .. }));
            if let Record::Note { key, .. } = rec {
                keys.push(key);
            }
        }
        assert_eq!(keys, [60, 61, 62, 63]);
    }

    #[test]
    fn velocity_levels() {
        for v in 1..=127 {
            assert_eq!(quantize_velocity(v, 127), v);
            assert_eq!(quantize_velocity(v, 1), 127);
            let q = quantize_velocity(v, 8);
            assert!(q >= v && q - v < 16, "{v} -> {q}");
        }
        assert_eq!((quantize_velocity(64, 2), quantize_velocity(65, 2)), (64, 127));
    }

    /// Pack a raw track read through a window of `window` bytes (at least 16).
    fn pack_raw(raw: &[u8], window: usize, scratch: &mut Scratch, dedup: &Dedup) -> PackedTrack {
        let mut buf = vec![0u8; window];
        pack_track(&mut Input::streaming(&mut buf, raw, raw.len()), 127, scratch, dedup, None).unwrap()
    }

    /// Pack one raw track into a (one-track) MidiFile.
    fn pack_one(raw: &[u8]) -> MidiFile {
        let dedup = Dedup::new();
        let t = pack_raw(raw, 1 << 10, &mut Scratch::default(), &dedup);
        MidiFile::assemble(96, [vec![t]], dedup, 0, Default::default())
    }

    #[test]
    fn repeated_passages_are_stored_once() {
        // 3 tracks: the same 2000-note pattern twice, and once more with other velocities
        // (same bytes after the first note's explicit velocity, so mostly shared too).
        let track = |vel: u8| {
            let mut raw = vec![];
            for i in 0..2000u32 {
                let key = 30 + (i * 7 % 60) as u8;
                raw.extend_from_slice(&[0x00, 0x90, key, vel, 0x05, 0x80, key, 0]);
            }
            raw
        };
        let dedup = Dedup::new();
        let mut scratch = Scratch::default();
        let tracks: Vec<_> = [track(100), track(100), track(90)]
            .iter()
            .map(|raw| vec![pack_raw(raw, 1 << 10, &mut scratch, &dedup)])
            .collect();
        let m = MidiFile::assemble(96, tracks, dedup, 0, Default::default());
        assert_eq!(m.note_tracks, 3);
        assert_eq!(m.channels_used, 0b1); // all on channel 0
        assert!((m.store.len() as u64) < m.logical_bytes / 2, "{} of {}", m.store.len(), m.logical_bytes);
        // every track still decodes to the same notes
        for i in 0..3 {
            let mut r = TrackReader::default();
            let mut n = 0;
            while let Some((tick, rec)) = r.next(m.track(i)) {
                let Record::Note { key, dur, .. } = rec else { panic!() };
                assert_eq!((tick, key, dur), (n * 5, 30 + (n * 7 % 60) as u8, Some(5)));
                n += 1;
            }
            assert_eq!(n, 2000);
        }
    }

    /// A 256-key file: keys 128..=255 are the whole note byte after an explicit status. They keep
    /// their key through packing (stored as status 0x8n), whichever way the track is read, and
    /// ordinary notes around them are unaffected.
    #[test]
    fn keys_above_127_survive_packing() {
        let keys = [60u8, 128, 200, 255, 127, 130, 255, 61];
        let mut raw = vec![];
        let mut want = vec![];
        for (i, &key) in keys.iter().enumerate() {
            let ch = (i % 2) as u8;
            // note-on, note-off after 5 ticks (the second one as note-on with velocity 0)
            raw.extend_from_slice(&[0x00, 0x90 | ch, key, 100, 0x05]);
            raw.extend_from_slice(&if i % 3 == 0 { [0x90 | ch, key, 0] } else { [0x80 | ch, key, 64] });
            want.push((i as u64 * 5, ch, key));
        }
        // a controller value with the high bit set stays 7 bits
        raw.extend_from_slice(&[0x00, 0xB0, 7, 0x85]);
        // a delta that needs the general path
        raw.extend_from_slice(&[0x81, 0x00, 0x90, 250, 90, 0x01, 0x80, 250, 0]);
        want.push((8 * 5 + 128, 0, 250));
        for window in [16usize, 1 << 10] {
            let dedup = Dedup::new();
            let t = pack_raw(&raw, window, &mut Scratch::default(), &dedup);
            let m = MidiFile::assemble(96, [vec![t]], dedup, 0, Default::default());
            assert_eq!(m.pitch_range, Some((60, 255)), "window {window}");
            assert_eq!(m.note_count, keys.len() as u64 + 1);
            let mut r = TrackReader::default();
            let mut got = vec![];
            while let Some((tick, rec)) = r.next(m.track(0)) {
                match rec {
                    Record::Note { ch, key, vel, dur } => {
                        assert_eq!(vel, 127.min(if key == 250 { 90 } else { 100 }));
                        assert_eq!(dur, Some(if key == 250 { 1 } else { 5 }));
                        got.push((tick, ch, key));
                    }
                    Record::Other { status, d1, d2 } => assert_eq!((status, d1, d2), (0xB0, 7, 5)),
                    Record::Sysex { .. } => panic!(),
                }
            }
            assert_eq!(got.len(), want.len(), "window {window}");
            assert_eq!(got, want, "window {window}");
        }
    }

    pub(super) struct Rng(pub u64);

    impl Rng {
        pub fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// What a raw track should pack to.
    pub(super) struct Expected {
        pub records: Vec<(u64, Record)>,
        tempos: Tempos,
        end_tick: u64,
        /// Bit per channel that has any event.
        channels: u16,
    }

    /// A random raw track (overlapping notes on a few keys, controllers, running status,
    /// tempo, long meta and sysex payloads) and what packing it should give, with the
    /// note-offs paired to note-ons the slow, obvious way.
    pub(super) fn random_track(rng: &mut Rng, events: usize) -> (Vec<u8>, Expected) {
        let mut raw = vec![];
        let mut want = Expected { records: vec![], tempos: Tempos::default(), end_tick: 0, channels: 0 };
        let mut open: std::collections::HashMap<(u8, u8), std::collections::VecDeque<usize>> = Default::default();
        let (mut tick, mut prev_status) = (0u64, 0u8);
        for _ in 0..events {
            let delta = match rng.below(10) {
                0 => rng.below(300_000),
                1..=4 => 0,
                _ => rng.below(8),
            } as u32;
            tick += delta as u64;
            put_vlv(&mut raw, delta as u64);
            let (ch, key) = (rng.below(5) as u8, 60 + rng.below(4) as u8);
            let omit = rng.below(2) == 0; // running status, when the status repeats
            let mut channel = |raw: &mut Vec<u8>, status: u8, data: &[u8]| {
                if status != prev_status || !omit {
                    raw.push(status);
                }
                prev_status = status;
                raw.extend_from_slice(data);
            };
            let kind = rng.below(15);
            if kind < 12 {
                want.channels |= 1 << ch;
            }
            match kind {
                0..=5 => {
                    let vel = 1 + rng.below(127) as u8;
                    channel(&mut raw, 0x90 | ch, &[key, vel]);
                    want.records.push((tick, Record::Note { ch, key, vel, dur: None }));
                    open.entry((ch, key)).or_default().push_back(want.records.len() - 1);
                }
                6..=8 => {
                    if rng.below(2) == 0 {
                        channel(&mut raw, 0x80 | ch, &[key, rng.below(128) as u8]);
                    } else {
                        channel(&mut raw, 0x90 | ch, &[key, 0]);
                    }
                    if let Some(i) = open.get_mut(&(ch, key)).and_then(|q| q.pop_front()) {
                        let Record::Note { ch, key, vel, .. } = want.records[i].1 else { unreachable!() };
                        let dur = Some((tick - want.records[i].0) as u32);
                        want.records[i].1 = Record::Note { ch, key, vel, dur };
                    }
                }
                9 => {
                    let (d1, d2) = (rng.below(128) as u8, rng.below(128) as u8);
                    channel(&mut raw, 0xB0 | ch, &[d1, d2]);
                    want.records.push((tick, Record::Other { status: 0xB0 | ch, d1, d2 }));
                }
                10 => {
                    let d1 = rng.below(128) as u8;
                    channel(&mut raw, 0xC0 | ch, &[d1]);
                    want.records.push((tick, Record::Other { status: 0xC0 | ch, d1, d2: 0 }));
                }
                11 => {
                    let (d1, d2) = (rng.below(128) as u8, rng.below(128) as u8);
                    channel(&mut raw, 0xE0 | ch, &[d1, d2]);
                    want.records.push((tick, Record::Other { status: 0xE0 | ch, d1, d2 }));
                }
                12 => {
                    let t = 1 + rng.below(0xFF_FFFF) as u32;
                    raw.extend_from_slice(&[0xFF, 0x51, 3, (t >> 16) as u8, (t >> 8) as u8, t as u8]);
                    want.tempos.push(tick, t);
                    prev_status = 0;
                }
                _ => {
                    // other meta or sysex, sometimes longer than the read window
                    let n = if rng.below(4) == 0 { 100 + rng.below(200) } else { rng.below(20) } as usize;
                    let sysex = rng.below(2) != 0;
                    raw.extend_from_slice(if sysex { &[0xF0] } else { &[0xFF, 0x01] });
                    if sysex && n > 0 {
                        want.records.push((tick, Record::Sysex { status: 0xF0, at: 0, len: n as u32 }));
                    }
                    put_vlv(&mut raw, n as u64);
                    raw.extend(std::iter::repeat(0x55).take(n));
                    prev_status = 0;
                }
            }
        }
        want.end_tick = tick;
        (raw, want)
    }

    pub(super) fn decode(m: &MidiFile, i: usize) -> Vec<(u64, Record)> {
        let (mut r, mut out) = (TrackReader::default(), vec![]);
        while let Some((tick, mut rec)) = r.next(m.track(i)) {
            if let Record::Sysex { at, len, status } = &mut rec {
                // the payload is all 0x55 in these tracks; its place in the store is not the point
                assert!(m.sysex(*at, *len).iter().all(|&b| b == 0x55) && *status == 0xF0);
                *at = 0;
            }
            out.push((tick, rec));
        }
        out
    }

    /// Chords of plain notes, of which some are longer than a bulk read takes at once.
    fn chords(rng: &mut Rng) -> Vec<u8> {
        let mut raw = vec![0, 0x90];
        for _ in 0..200 {
            let (keys, vel) = (rng.below(60) as u8 + 1, 60 + rng.below(3) as u8);
            for k in 0..keys {
                // Now and then one of its own velocity in the middle.
                raw.extend([30 + k, if rng.below(30) == 0 { 100 } else { vel }, 0]);
            }
            *raw.last_mut().unwrap() = 1 + rng.below(3) as u8;
            for k in 0..keys {
                raw.extend([30 + k, 0, 0]);
            }
            *raw.last_mut().unwrap() = rng.below(4) as u8;
        }
        raw.extend([30, 1]);
        raw
    }

    #[test]
    fn reading_to_a_tick_gives_what_reading_one_by_one_does() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut longest = 0;
        for seed in 0..200 {
            let raw = if seed % 4 == 0 { chords(&mut rng) } else { random_track(&mut rng, 1 + (seed * 7) % 900).0 };
            let m = pack_one(&raw);
            let t = m.track(0);
            let (mut one, mut r, mut tick) = (TrackReader::default(), TrackReader::default(), 0);
            let (mut keys, mut at) = (vec![0u8; 100_000], 0);
            loop {
                // To some tick, and at most this many times.
                let (end, most) = (tick + rng.below(40) * rng.below(40), 1 + rng.below(200));
                let (mut got, mut times) = (vec![], 0);
                r.read_to(t, end, &mut keys, &mut at, |tick, rec| {
                    got.push((tick, rec));
                    times += 1;
                    times < most
                });
                for (tick, rec) in got {
                    let mut next = || one.next_before(t, end).expect("a record too many");
                    match rec {
                        Bulk::Notes { ch, vel, dur, at, n } => {
                            longest = longest.max(n);
                            for &key in &keys[at..at + n] {
                                assert_eq!(next(), (tick, Record::Note { ch, key, vel, dur: dur.checked_sub(1) }), "seed {seed}");
                            }
                        }
                        Bulk::Other(rec) => assert_eq!(next(), (tick, rec), "seed {seed}"),
                    }
                }
                // Both stand at the same place, also when it was stopped or had nothing to read.
                assert_eq!(format!("{r:?}"), format!("{one:?}"), "seed {seed}");
                if times < most {
                    assert!(one.next_before(t, end).is_none(), "seed {seed}: it left some");
                    tick = end;
                }
                if r.peek_tick(t).is_none() {
                    break;
                }
            }
        }
        assert_eq!(longest, 16);
    }

    #[test]
    fn packing_matches_a_naive_model() {
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        for seed in 0..300 {
            let events = if seed % 50 == 0 { 5000 } else { 1 + rng.below(200) as usize };
            let (raw, want) = random_track(&mut rng, events);
            // a tiny window forces refills in the middle of events and payloads
            for window in [16, 17, 64, 1 << 20] {
                let dedup = Dedup::new();
                let t = pack_raw(&raw, window, &mut Scratch::default(), &dedup);
                let m = MidiFile::assemble(96, [vec![t]], dedup, 0, Default::default());
                assert_eq!(decode(&m, 0), want.records, "seed {seed}, window {window}");
                assert_eq!((&*m.tempos, m.end_tick), (&want.tempos, want.end_tick));
                let notes = want.records.iter().filter(|r| matches!(r.1, Record::Note { .. })).count();
                assert_eq!(m.note_count, notes as u64);
            }
            // a track already in memory
            let (dedup, mut raw) = (Dedup::new(), raw);
            let t = pack_track(&mut Input::whole(&mut raw), 127, &mut Scratch::default(), &dedup, None).unwrap();
            let m = MidiFile::assemble(96, [vec![t]], dedup, 0, Default::default());
            assert_eq!(decode(&m, 0), want.records, "seed {seed}, whole");
        }
    }

    /// Walks `input` from `at`, stopping after `most` events, and notes each event in `out`.
    fn walk_some<R: Read>(input: &mut Input<R>, at: &mut WalkState, most: usize, out: &mut Vec<(u64, [u32; 4], Vec<u8>)>) -> bool {
        let mut n = 0;
        walk_raw_track(input, at, |tick, ev| {
            out.push(match ev {
                RawEvent::Channel { status, d1, d2 } => (tick, [0, status as u32, d1 as u32, d2 as u32], vec![]),
                RawEvent::Tempo(t) => (tick, [1, t, 0, 0], vec![]),
                RawEvent::SysEx(status, bytes) => (tick, [2, status as u32, 0, 0], bytes.to_vec()),
                RawEvent::Skipped(len) => (tick, [3, len as u32, 0, 0], vec![]),
            });
            n += 1;
            n < most
        })
        .unwrap()
    }

    #[test]
    fn a_walk_stopped_anywhere_goes_on_where_it_was() {
        let mut rng = Rng(0x0DDB_1A5E_5BAD_5EED);
        for seed in 0..100 {
            let events = 1 + rng.below(200) as usize;
            let (raw, want) = random_track(&mut rng, events);
            for window in [16, 1 << 20] {
                let (mut buf, mut at, mut whole) = (vec![0; window], WalkState::default(), vec![]);
                assert!(walk_some(&mut Input::streaming(&mut buf, &raw[..], raw.len()), &mut at, usize::MAX, &mut whole));
                assert_eq!((whole.len(), at.tick), (events, want.end_tick), "seed {seed}");
                for most in [1, 2, 7, 100] {
                    let (mut buf, mut now, mut parts) = (vec![0; window], WalkState::default(), vec![]);
                    let mut input = Input::streaming(&mut buf, &raw[..], raw.len());
                    loop {
                        let over = walk_some(&mut input, &mut now, most, &mut parts);
                        // Someone who starts here, knowing no more than `now`, reads the rest.
                        let (mut from, mut rest) = (now, parts.clone());
                        let left = &raw[raw.len() - input.remaining()..];
                        assert!(walk_some(&mut Input::streaming(&mut vec![0; window], left, left.len()), &mut from, usize::MAX, &mut rest));
                        assert!(rest == whole && from == at, "seed {seed}, window {window}, every {most}");
                        if over {
                            break;
                        }
                        assert_eq!(parts.len() % most, 0);
                    }
                    assert!(parts == whole && now == at, "seed {seed}, window {window}, every {most}");
                }
            }
        }
    }

    #[test]
    fn file_stream_and_big_tracks_load_the_same() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, 3, 0, 96]);
        let mut wants = vec![];
        for events in [2000, 3, 800] {
            let (raw, want) = random_track(&mut rng, events);
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(raw.len() as u32).to_be_bytes());
            file.extend_from_slice(&raw);
            wants.push(want.records);
        }
        let path = std::env::temp_dir().join(format!("fmp_parser_test_{}.mid", std::process::id()));
        std::fs::write(&path, &file).unwrap();
        let progress = Progress::default();
        let from_file = MidiFile::open_and_parse(&path, 127, &progress).unwrap();
        let read = progress.bytes.load(std::sync::atomic::Ordering::Relaxed);
        assert!(read >= file.len() as u64 - 14 - 3 * 8);
        // Every track cut into pieces: the same, and nothing is counted twice.
        for piece_events in [1, 50, 1000] {
            let progress = Progress::default();
            let m = MidiFile::open_and_parse_with(&path, 127, |_, _| true, piece_events, &progress).unwrap();
            for (i, want) in wants.iter().enumerate() {
                assert_eq!(&decode(&m, i), want, "pieces of {piece_events}, track {i}");
            }
            assert_eq!((m.note_count, m.end_tick, m.file_bytes), (from_file.note_count, from_file.end_tick, file.len() as u64));
            assert_eq!((progress.bytes.load(std::sync::atomic::Ordering::Relaxed), m.tracks.len()), (read, 3));
        }
        let _ = std::fs::remove_file(&path);
        // all tracks pooled; only the biggest cut into pieces; all of them
        for pooled_max in [usize::MAX, 1000, 0] {
            for (piece_events, held_max) in [(1, 100), (50, 100), (50, 1 << 20), (1000, 100)] {
                let what = format!("pooled_max {pooled_max}, pieces of {piece_events}, {held_max} bytes held");
                let progress = Progress::default();
                let m = MidiFile::parse_stream_with(Plain(&file[..]), 127, pooled_max, held_max, piece_events, &progress).expect(&what);
                for (i, want) in wants.iter().enumerate() {
                    assert_eq!(&decode(&m, i), want, "{what}, track {i}");
                }
                assert_eq!((m.note_count, m.end_tick, m.file_bytes), (from_file.note_count, from_file.end_tick, file.len() as u64));
                assert_eq!(progress.notes.load(std::sync::atomic::Ordering::Relaxed), m.note_count);
                assert_eq!(progress.midi_bytes.load(std::sync::atomic::Ordering::Relaxed), file.len() as u64 - 14);
            }
            // Broken off in the middle of any track: an error, and it does end.
            for len in (20..file.len()).step_by(997) {
                assert!(MidiFile::parse_stream_with(Plain(&file[..len]), 127, pooled_max, 100, 50, &Progress::default()).is_err());
            }
        }
        for (i, want) in wants.iter().enumerate() {
            assert_eq!(&decode(&from_file, i), want, "file, track {i}");
        }
    }
    /// The last track is cut long after all others are packed, and longer than it takes to read.
    #[test]
    fn a_giant_track_between_small_ones_loads_in_order() {
        let mut rng = Rng(0x3141_5926_5358_9793);
        let mut file = b"MThd\0\0\0\x06\0\x01\0\x05\0\x60".to_vec();
        let mut wants = vec![];
        for events in [100, 4000, 100, 100, 4000] {
            let (raw, want) = random_track(&mut rng, events);
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(raw.len() as u32).to_be_bytes());
            file.extend_from_slice(&raw);
            wants.push(want.records);
        }
        for _ in 0..20 {
            let m = MidiFile::parse_stream_with(Plain(&file[..]), 127, 10_000, 1000, 50, &Progress::default()).unwrap();
            for (i, want) in wants.iter().enumerate() {
                assert_eq!(&decode(&m, i), want, "track {i}");
            }
        }
    }

    /// A file whose tracks are these bytes.
    fn file_of(tracks: &[&[u8]]) -> Vec<u8> {
        let mut file = b"MThd\0\0\0\x06\0\x01".to_vec();
        file.extend((tracks.len() as u16).to_be_bytes());
        file.extend([0, 96]);
        for t in tracks {
            file.extend(b"MTrk");
            file.extend((t.len() as u32).to_be_bytes());
            file.extend(*t);
        }
        file
    }

    /// Calls `each` with how many bytes were read before every read.
    struct Watched<'a, F: FnMut(u64)>(&'a [u8], u64, F);

    impl<F: FnMut(u64)> Read for Watched<'_, F> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            (self.2)(self.1);
            let n = self.0.read(buf)?;
            self.1 += n as u64;
            Ok(n)
        }
    }

    #[test]
    fn a_damaged_giant_track_ends_the_load_and_says_why() {
        let giant = [&[0, 0x90, 60, 100].repeat(20_000)[..], &[0, 0xF5, 1, 2]].concat();
        let small = [0, 0x90, 60, 100, 9, 60, 0];
        // Copies follow, which nobody packs: they are not all read first (it would take 4 s).
        let file = file_of(&[&[&small[..], &giant[..]][..], &vec![&small[..]; 2000][..]].concat());
        let read = std::cell::Cell::new(0);
        let slow = Watched(&file, 0, |n| {
            read.set(n);
            if n > giant.len() as u64 + 100 { std::thread::sleep(std::time::Duration::from_millis(1)) }
        });
        let e = MidiFile::parse_stream_with(Plain(slow), 127, 1000, 1 << 20, 50, &Progress::default()).err().unwrap();
        assert_eq!(e.0, "Unknown MIDI status byte: 0xF5");
        assert!(read.get() < file.len() as u64 * 9 / 10, "read {} of {}", read.get(), file.len());
        // What follows makes no sense either: the first damage is the reason.
        let mut file = file_of(&[&small, &giant, &small]);
        let at = file.len() - small.len() - 8;
        file[at] = b'X';
        for _ in 0..50 {
            let e = MidiFile::parse_stream_with(Plain(&file[..]), 127, 1000, 1000, 50, &Progress::default()).err().unwrap();
            assert_eq!(e.0, "Unknown MIDI status byte: 0xF5");
        }
    }

    #[test]
    fn cancelling_an_archive_says_so() {
        struct Counted<'a>(&'a [u8], &'a Progress);
        impl Read for Counted<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(buf)?;
                self.1.add(n as u64)?;
                Ok(n)
            }
        }
        let giant = [1, 0x90, 60, 100, 1, 0x80, 60, 0].repeat(100_000); // (more than a window holds)
        let file = file_of(&[&giant[..]; 4]);
        for at in (0..60).map(|i| i * file.len() as u64 / 60) {
            let progress = Progress::default();
            let r = std::thread::scope(|s| {
                s.spawn(|| {
                    while progress.bytes.load(std::sync::atomic::Ordering::Relaxed) < at { std::hint::spin_loop() }
                    progress.cancel();
                });
                MidiFile::parse_stream_with(Plain(Counted(&file, &progress)), 127, 1000, 5000, 50, &progress)
            });
            assert_eq!(r.err().unwrap().0, "Load cancelled", "after {at} bytes");
        }
    }

    /// Reading ahead of the threads that cut has one limit for all giant tracks together.
    #[test]
    fn giant_tracks_are_not_all_unpacked_at_once() {
        let giant = [1, 0x90, 60, 100, 1, 0x80, 60, 0].repeat(350 << 7);
        let file = file_of(&[&giant[..]; 8]);
        let (progress, mut most) = (Progress::default(), 0);
        let load = |n: &std::sync::atomic::AtomicU64| n.load(std::sync::atomic::Ordering::Relaxed);
        let watched = Watched(&file, 0, |n| most = most.max(n.saturating_sub(load(&progress.live_bytes) + load(&progress.midi_bytes))));
        let m = MidiFile::parse_stream_with(Plain(watched), 127, 1000, 1, 50, &progress).unwrap();
        assert_eq!(m.note_count, 8 * (350 << 7));
        assert!(most < 1600 << 10, "{} KB of {}", most >> 10, file.len() >> 10);
    }

    #[test]
    fn copies_of_earlier_tracks_are_packed_once_and_share_their_list() {
        // Tracks A B A C B A: copies apart from their originals, as in merged black MIDIs.
        let mut rng = Rng(42);
        let tracks: Vec<_> = [500, 300, 700].map(|events| random_track(&mut rng, events)).into();
        let order = [0, 1, 0, 2, 1, 0];
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, order.len() as u8, 0, 96]);
        for &t in &order {
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(tracks[t].0.len() as u32).to_be_bytes());
            file.extend_from_slice(&tracks[t].0);
        }
        let m = MidiFile::parse_stream(Plain(&file[..]), 127, &Progress::default()).unwrap();
        assert_eq!(m.tracks.len(), order.len());
        for (i, &t) in order.iter().enumerate() {
            assert_eq!(decode(&m, i), tracks[t].1.records, "track {i}");
        }
        assert!(std::sync::Arc::ptr_eq(&m.tracks[0], &m.tracks[2]) && std::sync::Arc::ptr_eq(&m.tracks[0], &m.tracks[5]));
        assert!(std::sync::Arc::ptr_eq(&m.tracks[1], &m.tracks[4]) && !std::sync::Arc::ptr_eq(&m.tracks[0], &m.tracks[1]));
        let notes: u64 = order.iter().map(|&t| tracks[t].1.records.iter().filter(|(_, r)| matches!(r, Record::Note { .. })).count() as u64).sum();
        assert_eq!((m.note_count, m.file_bytes), (notes, file.len() as u64));
    }
    #[test]
    fn a_track_starting_like_another_is_still_packed_as_itself() {
        // Same length and the same bytes up to the last note: no copy, so packed as itself.
        let body = |last_key: u8| {
            let mut raw = Vec::new();
            for _ in 0..20_000 { raw.extend_from_slice(&[0, 0x90, 60, 64, 1, 0x80, 60, 0]); }
            raw.extend_from_slice(&[0, 0x90, last_key, 64, 1, 0x80, last_key, 0, 0, 0xFF, 0x2F, 0]);
            raw
        };
        let (a, b) = (body(61), body(62));
        assert!(a.len() == b.len() && a[..a.len() - 12] == b[..b.len() - 12]);
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, 3, 0, 96]);
        for raw in [&a, &b, &a] {
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(raw.len() as u32).to_be_bytes());
            file.extend_from_slice(raw);
        }
        let m = MidiFile::parse_stream(Plain(&file[..]), 127, &Progress::default()).unwrap();
        let last_key = |i: usize| decode(&m, i).iter().rev().find_map(|(_, r)| match r { Record::Note { key, .. } => Some(*key), _ => None });
        assert_eq!((last_key(0), last_key(1), last_key(2)), (Some(61), Some(62), Some(61)));
        assert!(std::sync::Arc::ptr_eq(&m.tracks[0], &m.tracks[2]) && !std::sync::Arc::ptr_eq(&m.tracks[0], &m.tracks[1]));
        assert_eq!(m.note_count, 3 * 20_001);
    }
    #[test]
    fn tracks_are_read_past_the_headers_count() {
        let mut rng = Rng(7);
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, 1, 0, 96]); // says 1 track
        for _ in 0..3 {
            let (raw, _) = random_track(&mut rng, 50);
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(raw.len() as u32).to_be_bytes());
            file.extend_from_slice(&raw);
        }
        let tracks_end = file.len() as u64;
        file.extend_from_slice(b"junk"); // ignored
        let m = MidiFile::parse_stream_with(Plain(&file[..]), 127, usize::MAX, LOADING_MAX, 50, &Progress::default()).unwrap();
        assert_eq!((m.source_tracks, m.file_bytes), (3, tracks_end));
        assert_eq!(m.tracks.len(), 3);
        let path = std::env::temp_dir().join(format!("fmp_sat_test_{}.mid", std::process::id()));
        std::fs::write(&path, &file).unwrap();
        let f = MidiFile::open_and_parse(&path, 127, &Progress::default()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((f.note_count, f.tracks.len()), (m.note_count, 3));
    }

    #[test]
    fn splitting_by_channel_keeps_every_channel_the_same() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        for seed in 0..120 {
            let events = if seed % 40 == 0 { 4000 } else { 1 + rng.below(150) as usize };
            let (raw, want) = random_track(&mut rng, events);
            for (window, batch) in [(16, 1), (17, 7), (64, 100), (1 << 20, 16384)] {
                let dedup = Dedup::new();
                let mut buf = vec![0u8; window];
                let tracks = pack_track_split(&mut Input::streaming(&mut buf, &raw[..], raw.len()), 127, &dedup, batch).unwrap();
                let m = MidiFile::assemble(96, [tracks], dedup, 0, Default::default());
                let channels: Vec<u8> = (0..16).filter(|c| want.channels >> c & 1 == 1).collect();
                assert_eq!(m.tracks.len(), channels.len().max(1), "seed {seed}, batch {batch}");
                assert_eq!((m.source_tracks, &m.track_origin[..]), (1, &vec![0; m.tracks.len()][..]));
                for (i, &c) in channels.iter().enumerate() {
                    let of_channel: Vec<_> = want
                        .records
                        .iter()
                        .copied()
                        .filter(|(_, r)| match *r {
                            Record::Note { ch, .. } => ch == c,
                            Record::Other { status, .. } => status & 0x0F == c,
                            Record::Sysex { .. } => false, // belongs to no channel: dropped when split
                        })
                        .collect();
                    assert_eq!(decode(&m, i), of_channel, "seed {seed}, batch {batch}, channel {c}");
                }
                assert_eq!((&*m.tempos, m.end_tick), (&want.tempos, want.end_tick));
                let notes = want.records.iter().filter(|r| matches!(r.1, Record::Note { .. })).count();
                assert_eq!(m.note_count, notes as u64);
                // however many channels it was split into, it's one track with notes
                assert_eq!(m.note_tracks, usize::from(notes > 0));
            }
        }
    }

    #[test]
    fn channel_spread_is_judged_by_the_busiest_channel() {
        let track = |channels: &[u8]| {
            let mut raw = vec![];
            for i in 0..1000 {
                let ch = channels[i % channels.len()];
                raw.extend_from_slice(&[0, 0x90 | ch, 60, 100, 1, 0x80 | ch, 60, 0]);
            }
            raw
        };
        let judge = |raw: &mut Vec<u8>| spread_over_channels(&mut Input::whole(raw));
        assert!(judge(&mut track(&[0, 1, 2, 3])));
        assert!(!judge(&mut track(&[0])));
        assert!(!judge(&mut track(&[0, 0, 0, 0, 1])));
    }
    #[test]
    fn smpte_division_is_a_fixed_speed() {
        let hdr = |d: [u8; 2]| *b"MThd     ".iter().chain(&d).copied().collect::<Vec<u8>>().first_chunk::<14>().unwrap();
        // -1 fps, 255 ticks per frame: 255 ticks a second.
        assert_eq!(parse_header(&hdr([0xFF, 0xFF])).unwrap(), (2, 255));
        assert_eq!(smpte_tempo(&hdr([0xFF, 0xFF])), Some(1_000_000));
        assert_eq!(parse_header(&hdr([0xE7, 40])).unwrap(), (2, 25 * 40));
        assert!(parse_header(&hdr([0xE7, 0])).is_err());
        assert_eq!(smpte_tempo(&hdr([1, 0xE0])), None);
    }

    #[test]
    fn stuck_notes_cannot_grow_the_queue_without_bound() {
        let mut queue = Default::default();
        let mut seq = Sequencer::new(&mut queue);
        let (mut emitted, mut open, mut last) = (0u64, 0usize, 0u64);
        let n = MAX_PENDING as u64 * 2;
        let mut emit = |p: &Pending, _: &[u8]| {
            open += usize::from(p.dur == OPEN);
            last += p.since(last);
            assert_eq!(last as u32, p.tick);
            emitted += 1;
        };
        // Note-ons on one key and no note-off, as in a noise file.
        for tick in 0..n {
            seq.event(tick, 0x90, 0x60, 0x7F, &mut emit);
            assert!(seq.queue.len() <= MAX_PENDING);
        }
        seq.finish(&mut emit);
        assert_eq!(emitted, n);
        assert!(open <= MAX_PENDING); // (only those still waiting when the track ended)
    }

    /// Songs with more ticks than 32 bits hold are rare; what there can be millions of must not
    /// grow for them.
    #[test]
    fn events_waiting_to_be_packed_stay_small() {
        assert_eq!((std::mem::size_of::<Pending>(), std::mem::size_of::<Event>()), (16, 8));
        assert_eq!(std::mem::size_of::<TrackReader>(), 32);
    }
}
