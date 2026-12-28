use std::fs::File;
use std::io::{Error as IoError, Read};
use std::collections::HashMap;
use std::path::Path;

use rayon::prelude::*;

use pieces::{Buffer, Held, Bytes, Crew, Sizes, MIDZ_SIZES, SIZES};

use crate::tempo::Tempos;

mod chords;
mod pair;
mod pieces;
mod repeats;

use chords::Dedup;
pub use chords::{Chord, Chunk, ChordReader, Moment, Place, Track};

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
    /// Pieces of giant tracks that didn't begin where they were guessed to (see `pieces`).
    pub wrong_cuts: std::sync::atomic::AtomicU64,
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

/// One event of a packed track (see `Track::records`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Record {
    /// `dur` is None for a note that is never released.
    Note { ch: u8, key: u8, vel: u8, dur: Option<u32> },
    Other { status: u8, d1: u8, d2: u8 },
    /// SysEx (`status` 0xF0) or an escaped message (0xF7): `len` payload bytes at `at` in
    /// `MidiFile::store`. An 0xF0 message is sent as 0xF0 followed by the payload.
    Sysex { status: u8, at: usize, len: u32 },
}

#[derive(Debug, Default)]
pub struct MidiFile {
    pub division: u16,
    /// Each track's chunk ids, in order (see `chords`). Identical tracks share
    /// one list: merged black MIDIs are mostly copies, and the lists were most of the memory.
    pub tracks: Vec<std::sync::Arc<[u32]>>,
    /// For each packed track, the track of the file it is.
    pub track_origin: Vec<u32>,
    /// Whether each packed track has any notes.
    pub track_has_notes: Vec<bool>,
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
    /// How many chords the notes are, and at how many moments of a track something is struck (see
    /// `chords`; copies of a track count once).
    pub chords: u64,
    pub moments: u64,
    /// What is wrong with the file, if anything: then this is what could be read of it.
    pub damage: Option<String>,
}

/// Where a file ended too early.
#[derive(Default)]
struct Broken {
    /// The track it ended in, and how many more there should be.
    cut: Option<usize>,
    missing: usize,
    /// What the archive it is in says about it.
    why: Option<String>,
}

/// A source that ends where it fails, and keeps why.
struct UntilError<S>(S, Option<String>);

impl<S: Read> Read for UntilError<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.1.is_some() {
            return Ok(0);
        }
        match self.0.read(buf) {
            Err(e) if e.kind() != std::io::ErrorKind::Interrupted => {
                self.1 = Some(e.to_string());
                Ok(0)
            }
            r => r,
        }
    }
}

/// Fill `buf` as far as `r` goes; how many bytes that is.
fn read_most(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let len = buf.len();
    let mut left = buf;
    while !left.is_empty() {
        match r.read(left) {
            Ok(0) => break,
            Ok(n) => left = &mut left[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(len - left.len())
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

    /// The tracks that differ, and for each track which of those it is. (Identical ones share their list.) What
    /// is the same for copies is worked out once: some songs are one track of 4 GB, 65,535 times.
    pub fn distinct(&self) -> (Vec<usize>, Vec<usize>) {
        let (mut distinct, mut seen) = (Vec::new(), HashMap::new());
        let of = self.tracks.iter().enumerate().map(|(i, t)| *seen.entry(t.as_ptr()).or_insert_with(|| {
            distinct.push(i);
            distinct.len() - 1
        })).collect();
        (distinct, of)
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
    /// Open and parse a MIDI file, packing its tracks on all cores (see `pieces`). Each thread reads
    /// what it packs through a small buffer of its own, so raw bytes never pile up in memory.
    /// `vel_levels` (1..=127) quantizes velocities: 127 keeps them exact, with fewer levels more
    /// notes are alike.
    /// `progress` is increased by the bytes read (for a progress bar).
    /// Of a damaged file, what makes sense is loaded: a track ends at the first byte that is no event, and the
    /// song where the file does, or where there should be a track and is none (see `MidiFile::damage`).
    pub fn open_and_parse<P: AsRef<Path>>(
        path: P,
        vel_levels: u8,
        progress: &Progress,
    ) -> Result<Self, ParseError> {
        Self::open_and_parse_with(path.as_ref(), vel_levels, SIZES, rayon::current_num_threads(), progress)
    }

    fn open_and_parse_with(path: &Path, vel_levels: u8, sizes: Sizes, threads: usize, progress: &Progress) -> Result<Self, ParseError> {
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
        let mut broken = Broken::default();
        while chunks.len() < num_tracks as usize || pos < file_bytes {
            let mut h = [0u8; 8];
            let there = read_at(&file, pos, &mut h).is_ok();
            if &h[..4] != b"MTrk" || !there {
                if chunks.is_empty() && num_tracks > 0 {
                    return Err(if there { "Invalid MTrk header" } else { "Truncated MIDI file" }.into());
                }
                break;
            }
            let len = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as u64;
            let have = len.min(file_bytes.saturating_sub(pos + 8));
            if have < len {
                broken.cut = Some(chunks.len());
            }
            chunks.push((pos + 8, have as usize));
            pos += 8 + have;
        }
        broken.missing = (num_tracks as usize).saturating_sub(chunks.len());

        // Step 2: read and pack them, the biggest first.
        progress.tracks_total.store(num_tracks as u64, std::sync::atomic::Ordering::Relaxed);
        let parse_start = std::time::Instant::now();
        let mut order: Vec<usize> = (0..chunks.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(chunks[i].1));
        let dedup = Dedup::new();
        let crew = Crew::new(&dedup, vel_levels, sizes, Some(path), None, progress);
        let (_, packed) = crew.with(threads, |feed| {
            for i in order {
                feed.track(i, chunks[i].1, || Bytes::OnDisk(chunks[i].0));
            }
        })?;
        drop(crew);
        let tracks = chunks.len();
        let packed = packed.into_iter().map(|(i, t)| (i as u32, 1, t)).collect();
        Ok(Self::assemble(division, tracks, packed, broken, dedup, file_bytes, parse_start.elapsed()).with_smpte_tempo(&hdr))
    }

    /// Parse a MIDI file from a sequential stream (e.g. a decompressor). This thread reads the
    /// tracks while others pack them. Only a few raw bytes are in memory at a time: a big track
    /// is packed in pieces as they come.
    pub(crate) fn parse_stream(r: impl Source, vel_levels: u8, progress: &Progress) -> Result<Self, ParseError> {
        Self::parse_stream_with(r, vel_levels, SIZES, HOT_MAX, LOADING_MAX, rayon::current_num_threads(), progress)
    }

    fn parse_stream_with(r: impl Source, vel_levels: u8, sizes: Sizes, hot_max: usize, held_max: u64, threads: usize, progress: &Progress) -> Result<Self, ParseError> {
        // A damaged archive is a file that ends where the damage is.
        let mut r = UntilError(r, None);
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
        let mut broken = Broken::default();
        let mut bad = "Truncated MIDI file";
        let dedup = Dedup::new();
        let budget = ByteBudget::new(held_max.max(3 * sizes.reach() as u64));
        // Buffers handed back for reuse: allocating each anew page-faulted every byte in. (Each kept
        // one is memory held.)
        let (free_tx, free_rx) = crossbeam_channel::bounded::<Vec<u8>>(REUSED_MOST);
        let crew = Crew::new(&dedup, vel_levels, sizes, None, Some(&budget), progress);
        // Returns the copies of earlier tracks: (track, the first one like it).
        let done = crew.with(threads, |feed| -> Result<Vec<(usize, usize)>, ParseError> {
            let mut copies = Vec::new();
            // Merged black MIDIs repeat whole tracks, not always in a row (one 17-billion-note file is
            // 98% copies of 1,390 tracks): a track whose bytes were seen is packed once.
            let mut seen = HashMap::<(u64, u64, usize), usize>::new();
            // Tracks up to `hot_max` are read here and compared with every track before: a copy goes no
            // further, so its bytes never leave the CPU's cache (writing every copy out to memory for
            // a worker cost this thread, which all else waits on, a third of its time). Bigger
            // ones are packed faster than they are unpacked, copy or not.
            let mut hot = Vec::new();
            let mut i = 0usize;
            // (start, track, length) of each track read, and the copies counted later
            let mut placed: Vec<(u64, usize, u64)> = Vec::new();
            let mut late: Vec<(u64, u64)> = Vec::new();
            // The header's count is a minimum (see `open_and_parse`): the end of the
            // stream ends the file, and what isn't a track after the count is ignored. (If there
            // should be one, the file is damaged: that is its end.)
            while !crew.stop.load(std::sync::atomic::Ordering::Relaxed) {
                let mut h = [0u8; 8];
                let there = read_most(&mut r, &mut h)?;
                if there < 8 || &h[..4] != b"MTrk" {
                    if there == 8 { bad = "Invalid MTrk header" }
                    if there == 0 || i < num_tracks as usize {
                        // The end: copies counted on the way make up the tracks not read.
                        late = r.0.late_copies();
                    }
                    break;
                }
                let mut len = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as usize;
                let start = file_bytes;
                let said = len;
                if len > hot_max {
                    len = crew.stream(feed, i, Some(len), &mut r, &budget, (&free_tx, &free_rx))?;
                } else {
                    // One big read (the decompressor pays per call) into the buffer this thread
                    // keeps; only its growth is ever zeroed.
                    if hot.len() < len { hot.resize(len, 0); }
                    len = read_most(&mut r, &mut hot[..len])?;
                    let first = *seen.entry(raw_key(&hot[..len])).or_insert(i);
                    if first != i {
                        progress.track_done(len as u64, 1, crew.notes_of(first));
                        copies.push((i, first));
                    } else {
                        if !budget.acquire(len as u64) {
                            break; // (a track failed: whoever had it says why)
                        }
                        let mut bytes = free_rx.try_recv().unwrap_or_default();
                        bytes.clear();
                        bytes.extend_from_slice(&hot[..len]);
                        let bytes = Held::Buffer(std::sync::Arc::new(Buffer { bytes, budget: &budget, free: Some(&free_tx) }));
                        feed.track(i, len, || Bytes::Held(vec![bytes.clone()], 0));
                    }
                }
                file_bytes += 8 + len as u64;
                if len < said {
                    (broken.cut, late) = (Some(i), r.0.late_copies());
                    i += 1;
                    break;
                }
                // Identical tracks may follow without their bytes being supplied.
                let extra = r.0.extra_copies(start, file_bytes);
                placed.push((start, i, len as u64));
                if extra > 0 {
                    file_bytes += extra * (8 + len as u64);
                    repeats.push((i, extra));
                    progress.track_done(len as u64, extra, 0); // (their notes are counted at the end)
                }
                i += 1 + extra as usize;
            }
            let covered = i as u64 + late.iter().map(|l| l.1).sum::<u64>();
            broken.missing = (num_tracks as u64).saturating_sub(covered) as usize;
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
            Ok(copies)
        });
        progress.add(0)?; // (if it was cancelled, that is why)
        // A track that failed says why. What the reader found wrong comes after it in the file.
        let (copies, mut packed) = done?;
        add_copies(&mut packed, copies?);
        drop(crew);
        broken.why = r.1;
        if packed.is_empty() && num_tracks > 0 {
            return Err(broken.why.unwrap_or(bad.into()).into());
        }
        let repeats: HashMap<usize, u64> = repeats.into_iter().collect();
        let packed: Vec<_> = packed.into_iter().map(|(i, t)| (i as u32, 1 + repeats.get(&i).unwrap_or(&0), t)).collect();
        // (a header can undercount: the last track read says how many there were)
        let tracks = packed.last().map_or(0, |(i, copies, _)| (*i as u64 + copies) as usize).max(num_tracks as usize - broken.missing);
        Ok(Self::assemble(division, tracks, packed, broken, dedup, file_bytes, parse_start.elapsed()).with_smpte_tempo(&hdr))
    }

    /// Parse a MIDI file in a midz archive, whose index says where its `tracks` are and which are copies
    /// of an earlier one: `r` leaves those out. `head` is the MThd. The other threads read the
    /// unpacked blocks themselves. `packed`: the archive's size, which `progress` counts up to.
    pub(crate) fn parse_midz(head: &[u8], r: midz::Reader, tracks: &[midz::Track], packed: u64, vel_levels: u8, progress: &Progress) -> Result<Self, ParseError> {
        Self::parse_midz_with(head, r, tracks, packed, vel_levels, MIDZ_SIZES, rayon::current_num_threads(), progress)
    }

    fn parse_midz_with(head: &[u8], mut r: midz::Reader, tracks: &[midz::Track], packed: u64, vel_levels: u8, sizes: Sizes, threads: usize, progress: &Progress) -> Result<Self, ParseError> {
        let hdr = head.first_chunk::<14>().filter(|h| h.starts_with(b"MThd")).ok_or("Not a MIDI file (invalid MThd header)")?;
        let (num_tracks, division) = parse_header(hdr)?;
        progress.tracks_total.store(num_tracks as u64, std::sync::atomic::Ordering::Relaxed);
        let parse_start = std::time::Instant::now();
        let mut file_bytes = 14u64;
        // Progress is counted by what came out, up to the archive's size.
        let (mut out, all) = (head.len() as u64, r.len.max(1));
        let at = |out: u64| (out as u128 * packed as u128 / all as u128) as u64;
        progress.add(at(out))?;
        let mut unit = || -> Result<midz::Piece, ParseError> {
            let p = r.unit().map_err(|e| e.to_string())?.ok_or("Truncated MIDI file")?;
            progress.add(at(out + p.len() as u64) - at(out))?;
            out += p.len() as u64;
            Ok(p)
        };
        let mut broken = Broken::default();
        let mut bad = "Truncated MIDI file";
        let dedup = Dedup::new();
        let crew = Crew::new(&dedup, vel_levels, sizes, None, None, progress);
        let done = crew.with(threads, |feed| -> Result<Vec<(usize, usize)>, ParseError> {
            let mut copies = Vec::new();
            let mut i = 0;
            // The header's count is a minimum, and what isn't a track after it is ignored (see `open_and_parse`).
            // A damaged archive is a file that ends where the damage is.
            while i < tracks.len() && !crew.stop.load(std::sync::atomic::Ordering::Relaxed) {
                let t = &tracks[i];
                if t.same_as != i {
                    progress.add(0)?; // (fails once cancelled)
                    progress.track_done(t.len.saturating_sub(8), 1, crew.notes_of(t.same_as));
                    copies.push((i, t.same_as));
                } else {
                    let first = match unit() {
                        Ok(first) => first,
                        Err(e) => { broken.why = Some(e.0); break }
                    };
                    let Some(h) = first.first_chunk::<8>() else { break };
                    if &h[..4] != b"MTrk" {
                        bad = "Invalid MTrk header";
                        break;
                    }
                    let len = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as u64;
                    if len + 8 < t.len {
                        return Err("The midz archive's index is wrong".into());
                    }
                    let (have, failed) = crew.units(feed, i, t.len as usize - 8, first.skip(8), &mut unit);
                    if (have as u64) < len {
                        // (nothing follows it)
                        (broken.cut, broken.why) = (Some(i), failed.map(|e| e.0));
                        file_bytes += 8 + have as u64;
                        i += 1;
                        break;
                    }
                }
                file_bytes += t.len;
                i += 1;
            }
            broken.missing = (num_tracks as usize).saturating_sub(i);
            Ok(copies)
        });
        progress.add(0)?; // (if it was cancelled, that is why)
        let (copies, mut packed) = done?;
        add_copies(&mut packed, copies?);
        drop((crew, r)); // (with the last unpacked blocks)
        if packed.is_empty() && num_tracks > 0 {
            return Err(broken.why.unwrap_or(bad.into()).into());
        }
        let tracks = packed.last().map_or(0, |t| t.0 + 1);
        let packed = packed.into_iter().map(|(i, t)| (i as u32, 1, t)).collect();
        Ok(Self::assemble(division, tracks, packed, broken, dedup, file_bytes, parse_start.elapsed()).with_smpte_tempo(hdr))
    }

    /// A MIDI given as its tracks' data (what follows each "MTrk" and length), each read
    /// to its end; the tracks are read in parallel and packed in this order.
    pub(crate) fn from_tracks<R: Read + Send>(division: u16, tracks: Vec<R>, vel_levels: u8, progress: &Progress) -> Result<Self, ParseError> {
        Self::from_tracks_with(division, tracks, vel_levels, SIZES, rayon::current_num_threads(), progress)
    }

    fn from_tracks_with<R: Read + Send>(division: u16, tracks: Vec<R>, vel_levels: u8, sizes: Sizes, threads: usize, progress: &Progress) -> Result<Self, ParseError> {
        progress.tracks_total.store(tracks.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let parse_start = std::time::Instant::now();
        let (dedup, budget) = (Dedup::new(), ByteBudget::new(LOADING_MAX));
        let (free_tx, free_rx) = crossbeam_channel::bounded::<Vec<u8>>(REUSED_MOST);
        let crew = Crew::new(&dedup, vel_levels, sizes, None, Some(&budget), progress);
        let count = tracks.len();
        let (lens, packed) = crew.with(threads, |feed| {
            tracks.into_par_iter().enumerate()
                .map(|(i, mut r)| crew.stream(feed, i, None, &mut r, &budget, (&free_tx, &free_rx)))
                .collect::<Result<Vec<usize>, ParseError>>()
        })?;
        drop(crew);
        let file_bytes = 14 + lens?.iter().map(|&len| 8 + len as u64).sum::<u64>();
        let packed = packed.into_iter().map(|(i, t)| (i as u32, 1, t)).collect();
        Ok(Self::assemble(division, count, packed, Broken::default(), dedup, file_bytes, parse_start.elapsed()))
    }

    /// With an SMPTE division the speed is fixed: the tempo events are ignored.
    fn with_smpte_tempo(mut self, hdr: &[u8; 14]) -> Self {
        if let Some(tempo) = smpte_tempo(hdr) {
            self.tempos = std::sync::Arc::new([(0, tempo)].into_iter().collect());
        }
        self
    }

    /// `packed`: (track of the file, how many identical tracks it stands for, track).
    fn assemble(
        division: u16,
        source_tracks: usize,
        mut packed: Vec<(u32, u64, PackedTrack)>,
        broken: Broken,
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
            track_has_notes: Vec::new(),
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
            chords: 0,
            moments: 0,
            damage: None,
        };
        let mut damaged = 0;
        let mut tempos = Vec::new();
        for ((origin, copies, t), list) in packed.into_iter().zip(shared) {
            if t.note_count > 0 {
                file.note_tracks += copies as usize;
            }
            if t.damaged || broken.cut == Some(origin as usize) {
                damaged += copies;
            }
            file.track_origin.push(origin);
            file.track_has_notes.push(t.note_count > 0);
            file.track_copies.push(copies);
            file.end_tick = file.end_tick.max(t.end_tick);
            file.note_count += t.note_count * copies;
            file.pitch_range = match (file.pitch_range, t.pitch_range) {
                (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
                (a, b) => a.or(b),
            };
            file.channels_used |= t.channels;
            if t.same_as.is_none() {
                file.chords += t.chords;
                file.moments += t.moments;
            }
            tempos.push(t.tempos);
            file.logical_bytes += t.logical_bytes * copies;
            file.tracks.push(list.expect("every track has its list"));
        }
        file.tempos = std::sync::Arc::new(Tempos::merged(tempos));
        let mut damage = Vec::new();
        if damaged > 0 {
            damage.push(format!("{damaged} track{} cut short", if damaged == 1 { "" } else { "s" }));
        }
        if broken.missing > 0 {
            damage.push(format!("{} of {} tracks missing", broken.missing, source_tracks + broken.missing));
        }
        file.damage = match (damage.join(", "), broken.why) {
            (what, Some(why)) if what.is_empty() => Some(why),
            (what, Some(why)) => Some(format!("{what} ({why})")),
            (what, None) => Some(what).filter(|w| !w.is_empty()),
        };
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
    /// Chunk ids from `Dedup::insert` (remapped by `assemble`).
    refs: Vec<u32>,
    logical_bytes: u64,
    tempos: Tempos,
    end_tick: u64,
    note_count: u64,
    pitch_range: Option<(u8, u8)>,
    channels: u16,
    chords: u64,
    moments: u64,
    /// It ends where its bytes stopped making sense.
    damaged: bool,
}

impl PackedTrack {
    /// Count in what `out` wrote of it. (Not its list.)
    fn add(&mut self, out: &chords::Writer) {
        self.logical_bytes += out.written;
        self.chords += out.chords;
        self.moments += out.moments;
        self.channels |= out.channels;
        for (keys, base) in out.keys.iter().zip([0, 128]) {
            if *keys != 0 {
                let (low, high) = (base + keys.trailing_zeros() as u8, base + 127 - keys.leading_zeros() as u8);
                self.pitch_range = Some(self.pitch_range.map_or((low, high), |(a, b)| (a.min(low), b.max(high))));
            }
        }
    }

    /// The same for a copy of this one, which is track `no` of the file.
    fn copy(&self, no: usize) -> Self {
        PackedTrack { same_as: Some(no as u32), refs: Vec::new(), tempos: self.tempos.clone(), ..*self }
    }
}

/// Put the copies of packed tracks, (track, the first one like it), among them.
fn add_copies(packed: &mut Vec<(usize, PackedTrack)>, copies: Vec<(usize, usize)>) {
    let copies: Vec<_> = copies.into_iter().map(|(i, first)| {
        let at = packed.binary_search_by_key(&first, |t| t.0).expect("the first of its kind is packed");
        (i, packed[at].1.copy(first))
    }).collect();
    packed.extend(copies);
    packed.sort_unstable_by_key(|t| t.0);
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

    /// The consumer is done (e.g. stopped on an error): wake and fail any waiter.
    fn close(&self) {
        self.used.lock().unwrap().1 = true;
        self.freed.notify_all();
    }
}

/// Longest SysEx payload kept (longer ones are dropped).
const MAX_SYSEX: usize = 1 << 16;

/// Most raw bytes held at once while they wait to be packed (see `ByteBudget`).
const LOADING_MAX: u64 = 256 << 20;

/// Buffers kept for the next bytes read from a stream.
const REUSED_MOST: usize = 64;

/// Tracks of a stream up to this size are checked for being copies, in one buffer the reading
/// thread keeps reusing (so it stays in the CPU's cache).
const HOT_MAX: usize = 8 << 20;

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

/// For the benchmark: pack one track's body on this thread; how many notes it held.
pub fn bench_pack(mut raw: Vec<u8>) -> u64 {
    let (dedup, len) = (Dedup::new(), raw.len());
    raw.resize(len + pair::BEHIND, 0);
    let mut pairer = pair::Pairer::new(&dedup, 127);
    pairer.track(&raw, len);
    pairer.found().0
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
mod tests;
