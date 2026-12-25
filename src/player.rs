use std::io::Write;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use rayon::prelude::*;

use crate::clock::PlaybackClock;
use crate::omnimidi::{pack_short, OmniMIDI};
use crate::output::{Output, OutputChoice, SvmsSetup};
use crate::parser::{Bulk, Record, TrackReader};
use crate::song::SongData;

#[cfg(test)]
use offs::NO_RUN_GROUPS;
use offs::{Off, OffRun, Offs, RUNS_MOST};
use pages::Pages;

mod offs;
mod pages;
mod par;

pub enum PlayerCommand {
    Play(Arc<SongData>),
    /// Close the song (unload).
    Stop,
    /// Silence everything the synth is doing or has queued, and wait at the start of the song.
    Halt,
    Pause,
    Resume,
    Seek(u64), // absolute time in microseconds
    SetOutput(OutputChoice),
    /// Max note-ons per second sent to the synth; 0 = no limit (skip only when lagging).
    SetSynthLimit(u32),
    /// Smart note skipping on/off. Off sends every note (for stress-testing a synth).
    SetSkipping(bool),
    /// Collapse stacks: the minimum re-strike gap per channel+key, in us; 0 = off (see
    /// `Skipper::collapse_us`).
    SetCollapse(u64),
    /// Write the per-second stats to a CSV file (see `StatsLog`).
    SetStatsLog(bool),
    /// Submit through SVMS's native batch API instead of one `SendDirectData` per message.
    SetSvmsBatch(bool),
    SetSvmsDirect(bool),
    /// Send each slice as raw MIDI bytes (running status) in long messages instead of one
    /// short message at a time (KDMAPI synths that understand it, e.g. OmniMIDI).
    SetLongData(bool),
}

/// Player-thread and synth performance over the last second.
#[derive(Clone, Debug, Default)]
pub struct SchedStats {
    /// MIDI messages sent to the synth per second.
    pub msgs_per_sec: u32,
    /// Distinct ticks (event batches) processed per second.
    pub ticks_per_sec: u32,
    /// Fraction of wall time spent inside synth calls.
    pub synth_busy: f32,
    /// Average time per synth call, in nanoseconds.
    pub synth_ns_per_msg: f32,
    /// Longest time one slice's synth calls took (µs). A synth that blocks
    /// (e.g. a full buffer) shows up here.
    pub worst_batch_us: u32,
    /// Fraction of wall time the player spent on its own work (decoding, queues).
    pub sched_busy: f32,
    /// Messages go to the synth through its batch entry point (one call per tick).
    pub batched: bool,
}

/// Accumulates `SchedStats` over one second.
struct StatsAcc {
    started: Instant,
    msgs: u64,
    ticks: u32,
    synth: Duration,
    worst_batch: Duration,
    sched: Duration,
}

impl StatsAcc {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            msgs: 0,
            ticks: 0,
            synth: Duration::ZERO,
            worst_batch: Duration::ZERO,
            sched: Duration::ZERO,
        }
    }

    fn take(&mut self) -> SchedStats {
        let wall = self.started.elapsed().as_secs_f64().max(1e-9);
        let stats = SchedStats {
            msgs_per_sec: (self.msgs as f64 / wall) as u32,
            ticks_per_sec: (self.ticks as f64 / wall) as u32,
            synth_busy: (self.synth.as_secs_f64() / wall) as f32,
            synth_ns_per_msg: (self.synth.as_nanos() as f64 / self.msgs.max(1) as f64) as f32,
            worst_batch_us: self.worst_batch.as_micros() as u32,
            sched_busy: (self.sched.as_secs_f64() / wall) as f32,
            batched: false, // filled in by the caller
        };
        *self = Self::new();
        stats
    }
}

/// A one-slot channel where a new value replaces an unread one: for state the UI only needs
/// the latest of. It is drained only while the UI repaints (not when minimized), so a queue
/// here would grow without bound.
#[derive(Clone)]
pub struct Latest<T>(Sender<T>, Receiver<T>);

pub fn latest<T>() -> (Latest<T>, Receiver<T>) {
    let (tx, rx) = crossbeam_channel::bounded(1);
    (Latest(tx, rx.clone()), rx)
}

impl<T> Latest<T> {
    pub fn send(&self, v: T) -> Result<(), ()> {
        if let Err(crossbeam_channel::TrySendError::Full(v)) = self.0.try_send(v) {
            let _ = self.1.try_recv();
            let _ = self.0.try_send(v);
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct PlayerTelemetry {
    pub notes_played: u64,
    pub nps: u64,
    /// Note-ons per second not played: skipped to keep the synth in time, or copies of
    /// a repeated track (see `MidiFile::track_copies`).
    pub skipped_nps: u64,
    /// How far behind the clock event sending is.
    pub lag_us: u64,
    pub polyphony: u32,
    pub peak_polyphony: u32,
    pub midi_path: String,
    pub playback_time_us: u64,
    pub duration_us: u64,
    pub is_playing: bool,
    pub stats: SchedStats,
    /// CSV file the stats are being logged to.
    pub log_path: Option<String>,
    /// SVMS's own view of the last second, when the output is SVMS.
    pub svms: Option<crate::svms::Stats>,
}

impl Default for PlayerTelemetry {
    fn default() -> Self {
        Self {
            notes_played: 0,
            nps: 0,
            skipped_nps: 0,
            lag_us: 0,
            polyphony: 0,
            peak_polyphony: 0,
            midi_path: "(none)".to_string(),
            playback_time_us: 0,
            duration_us: 0,
            is_playing: false,
            stats: SchedStats::default(),
            log_path: None,
            svms: None,
        }
    }
}

/// Per-second stats written as CSV rows, one file per song (or per time logging is
/// switched on), in a `stats` folder next to the executable.
struct StatsLog {
    file: std::io::BufWriter<std::fs::File>,
    path: String,
    started: Instant,
}

impl StatsLog {
    fn create(song_path: &str) -> std::io::Result<Self> {
        let dir = std::env::current_exe()?
            .parent()
            .map(|d| d.join("stats"))
            .unwrap_or_else(|| "stats".into());
        std::fs::create_dir_all(&dir)?;
        let stem = std::path::Path::new(song_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "song".into());
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let path = dir.join(format!("{stem}_{unix}.csv"));
        let mut file = std::io::BufWriter::new(std::fs::File::create(&path)?);
        writeln!(
            file,
            "wall_s,song_s,speed,output,skipping,nps,skipped_nps,polyphony,msgs_per_s,\
             ticks_per_s,synth_ns_per_msg,synth_busy_pct,worst_batch_us,player_busy_pct,lag_ms,batched"
        )?;
        Ok(Self {
            file,
            path: path.to_string_lossy().into_owned(),
            started: Instant::now(),
        })
    }

    fn row(&mut self, t: &PlayerTelemetry, speed: f64, output: &OutputChoice, skipping: bool) {
        let s = &t.stats;
        let output = match output {
            OutputChoice::Kdmapi => "kdmapi".to_owned(),
            OutputChoice::WinMM(id) => format!("winmm{id}"),
        };
        // Flushed per row so the file is usable while playing (and after a crash).
        let _ = writeln!(
            self.file,
            "{:.3},{:.3},{speed},{output},{skipping},{},{},{},{},{},{:.1},{:.2},{},{:.2},{:.3},{}",
            self.started.elapsed().as_secs_f64(),
            t.playback_time_us as f64 / 1e6,
            t.nps,
            t.skipped_nps,
            t.polyphony,
            s.msgs_per_sec,
            s.ticks_per_sec,
            s.synth_ns_per_msg,
            s.synth_busy * 100.0,
            s.worst_batch_us,
            s.sched_busy * 100.0,
            t.lag_us as f64 / 1e3,
            s.batched,
        )
        .and_then(|_| self.file.flush());
    }
}

/// Monotone priority queue on ticks (a radix heap): keys pushed are never below the
/// smallest key already taken, which holds for ticks during playback. Push is one Vec
/// append and the smallest key's items come out as a block, so it's O(1) amortized and
/// cache-friendly where a binary heap pays log n cache-missing steps per item.
///
/// Bucket 0 holds the items whose key equals `last`; bucket b > 0 holds keys whose
/// highest bit differing from `last` is bit b - 1. All of those share the upper 32 bits of
/// `last`, so only the lower ones are stored.
struct RadixHeap<T> {
    last: u64,
    buckets: [Vec<(u32, T)>; 33],
    /// Keys with other upper 32 bits than `last`, so after all in the buckets. Only a song of
    /// more than 2^32 ticks ever has any, and pays for whole keys.
    far: Vec<(u64, T)>,
}

impl<T: Copy> RadixHeap<T> {
    fn new() -> Self {
        Self {
            last: 0,
            buckets: std::array::from_fn(|_| Vec::new()),
            far: Vec::new(),
        }
    }

    /// The bucket of a key with the upper bits of `last`.
    #[inline]
    fn bucket(&self, low: u32) -> usize {
        (32 - (low ^ self.last as u32).leading_zeros()) as usize
    }

    #[inline]
    fn is_far(&self, key: u64) -> bool {
        (key ^ self.last) >> 32 != 0
    }

    /// The whole key of an item in a bucket.
    #[inline]
    fn whole(&self, low: u32) -> u64 {
        self.last >> 32 << 32 | low as u64
    }

    #[inline]
    fn push(&mut self, key: u64, item: T) {
        debug_assert!(key >= self.last, "radix heap keys must not go backwards");
        if self.is_far(key) {
            return self.far.push((key, item));
        }
        let b = self.bucket(key as u32);
        self.buckets[b].push((key as u32, item));
    }

    fn len(&self) -> usize {
        self.buckets.iter().map(Vec::len).sum::<usize>() + self.far.len()
    }

    /// Every item with its key, in no order.
    fn items(&self) -> impl Iterator<Item = (u64, T)> + '_ {
        self.buckets.iter().flatten().map(|&(low, item)| (self.whole(low), item)).chain(self.far.iter().copied())
    }

    /// The first bucket after 0 with anything in it.
    #[inline]
    fn first_bucket(&self) -> Option<usize> {
        (1..33).find(|&b| !self.buckets[b].is_empty())
    }

    /// Spread bucket `b` over the lower buckets, `last` becoming its smallest key.
    fn gather(&mut self, b: usize) {
        let mut items = std::mem::take(&mut self.buckets[b]);
        self.last = self.whole(items.iter().map(|&(k, _)| k).min().unwrap());
        // Every item now lands in a lower bucket, so bucket b stays empty.
        for &(k, item) in &items {
            let nb = self.bucket(k);
            self.buckets[nb].push((k, item));
        }
        items.clear();
        self.buckets[b] = items; // keep the allocation
    }

    /// The buckets are empty: on to the smallest far key, and the ones that share its upper bits.
    #[cold]
    fn gather_far(&mut self) {
        let far = std::mem::take(&mut self.far);
        self.last = far.iter().map(|&(k, _)| k).min().unwrap();
        for (k, item) in far {
            self.push(k, item);
        }
    }

    /// The smallest key if it is below `limit` (its items are then in bucket 0); otherwise None,
    /// and `last` stays where it was, so pushes at or after the caller's own position remain
    /// valid.
    fn min_key_below(&mut self, limit: u64) -> Option<u64> {
        if self.buckets[0].is_empty() {
            if let Some(b) = self.first_bucket() {
                // The least key bucket b can hold (it differs from `last` first at bit b - 1).
                if ((self.last >> (b - 1)) | 1) << (b - 1) >= limit
                    || self.buckets[b].iter().all(|&(k, _)| self.whole(k) >= limit)
                {
                    return None;
                }
                self.gather(b);
            } else {
                if self.far.iter().all(|&(k, _)| k >= limit) {
                    return None;
                }
                self.gather_far();
            }
        }
        (self.last < limit).then_some(self.last)
    }

    /// The smallest key without moving anything.
    fn peek_min(&self) -> Option<u64> {
        if !self.buckets[0].is_empty() {
            return Some(self.last);
        }
        match self.first_bucket() {
            Some(b) => self.buckets[b].iter().map(|&(k, _)| self.whole(k)).min(),
            None => self.far.iter().map(|&(k, _)| k).min(),
        }
    }

    /// The item pushed at `key` last, if nothing has come after it in its bucket.
    #[inline]
    fn last_at(&mut self, key: u64) -> Option<&mut T> {
        if self.is_far(key) {
            return self.far.last_mut().filter(|(k, _)| *k == key).map(|(_, item)| item);
        }
        let b = self.bucket(key as u32);
        self.buckets[b].last_mut().filter(|(k, _)| *k == key as u32).map(|(_, item)| item)
    }

    /// Move the items with the smallest key into `out` (call `min_key_below` first).
    #[inline]
    fn take_min(&mut self, out: &mut Vec<T>) {
        out.extend(self.buckets[0].drain(..).map(|(_, item)| item));
    }
}

/// A pending note-off: (channel, key).
type PendingOff = (u8, u8);

/// Playback position: a reader per track, and the note-offs that are due.
pub(crate) struct Cursor {
    readers: Vec<TrackReader>,
    offs: Offs,
}

/// A SysEx message to send. In a batch of messages it stands as `sysex_marker(index)`,
/// which no short message can be (their status byte is below 0xF0).
#[derive(Clone, Copy, Debug, PartialEq)]
struct SysexRef {
    status: u8,
    at: usize,
    len: u32,
}

/// A batch as raw MIDI bytes, sent through `send` in pieces of about `STREAM_CHUNK` bytes,
/// each one complete on its own. Consecutive messages with the same status leave it out
/// (running status), and note-offs go out as note-ons of velocity 0 so they keep the run
/// going. A SysEx takes a long message to itself, so a malformed one can't swallow what
/// follows it.
fn stream_chunks(song: &SongData, msgs: &[u32], sysex: &[SysexRef], bytes: &mut Vec<u8>, mut send: impl FnMut(&[u8])) {
    const STREAM_CHUNK: usize = 4096;
    let mut running = 0u8;
    bytes.clear();
    for &m in msgs {
        let mut flush = false;
        if m as u8 == 0xF0 {
            let x = sysex[(m >> 8) as usize];
            if !bytes.is_empty() {
                send(bytes);
                bytes.clear();
            }
            if x.status == 0xF0 {
                bytes.push(0xF0);
            }
            bytes.extend_from_slice(song.midi.sysex(x.at, x.len));
            flush = true;
        } else {
            let (mut status, d1, mut d2) = (m as u8, (m >> 8) as u8, (m >> 16) as u8);
            if status & 0xF0 == 0x80 {
                (status, d2) = (status | 0x10, 0);
            }
            if status != running {
                bytes.push(status);
                running = status;
            }
            bytes.push(d1);
            if !matches!(status & 0xF0, 0xC0 | 0xD0) {
                bytes.push(d2);
            }
        }
        if flush || bytes.len() >= STREAM_CHUNK {
            send(bytes);
            bytes.clear();
            running = 0;
        }
    }
    if !bytes.is_empty() {
        send(bytes);
    }
}

/// The song's clock and the synth's, read together: the song time and speed, and the synth's
/// clock (ticks now) and how many ticks a second it runs at.
#[derive(Clone, Copy)]
struct Clocks {
    now_us: u64,
    speed: f64,
    qpc: u64,
    freq: u64,
}

/// The synth-clock time of each tick of a slice (`out`, with where its messages end), given
/// the ticks' times (`Slice::times`) after the song time `first_us`. Late ones go as of now,
/// and no time is before the previous one (`last`, which is updated): order is kept.
fn stamp_slice(first_us: u64, times: &[(u32, u32)], c: Clocks, last: &mut u64, out: &mut Vec<(u64, u32)>) {
    out.clear();
    let ticks_per_song_us = c.freq as f64 / 1e6 / c.speed;
    for &(off, end) in times {
        let due = first_us + off as u64;
        let ahead = (due.saturating_sub(c.now_us) as f64 * ticks_per_song_us) as u64;
        *last = (c.qpc + ahead).max(*last);
        out.push((*last, end));
    }
}

fn sysex_marker(index: usize) -> u32 {
    0xF0 | (index as u32) << 8
}

/// Whether a SysEx payload resets the synth (GM on/off, GS or XG reset): what came
/// before it no longer matters.
fn is_reset(payload: &[u8]) -> bool {
    payload.windows(3).any(|w| w[0] == 0x7E && w[2] == 0x09)
        || payload.windows(4).any(|w| w == [0x40, 0x00, 0x7F, 0x00])
        || payload.windows(5).any(|w| w == [0x4C, 0x00, 0x00, 0x7E, 0x00])
}

/// Most SysEx messages replayed on a seek (the latest ones).
const CHASE_SYSEX: usize = 1024;

impl SeekResult {
    /// Whether both leave playback in the same state.
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        let due = |c: &Cursor| { let mut v: Vec<_> = c.offs.keys().collect(); v.sort(); v };
        self.started == other.started && self.chase == other.chase && self.controllers == other.controllers && self.sysex == other.sysex
            && format!("{:?}", self.cursor.readers) == format!("{:?}", other.cursor.readers) && due(&self.cursor) == due(&other.cursor)
    }
}

pub(crate) struct SeekResult {
    cursor: Cursor,
    /// Note-ons for notes that are sounding at the seek point.
    chase: Vec<u32>,
    /// Notes that started before the seek point.
    pub(crate) started: u64,
    /// SysEx, then program, controller, bend and pressure state at the seek point, to send
    /// before `chase` (SysEx as markers into `sysex`).
    controllers: Vec<u32>,
    sysex: Vec<SysexRef>,
}

/// What a controller-like record overwrites: the last of each kind is the state at a
/// seek point. Data entry and RPN/NRPN selects (CC 6, 38, 96-101) depend on one another
/// in order, so each of those is kept (per tick) instead of only the last.
fn controller_key(status: u8, d1: u8, tick: u64) -> u64 {
    let kind = match status & 0xF0 {
        0xB0 if matches!(d1, 6 | 38 | 96..=101) => d1 as u64 | tick << 16,
        0xB0 | 0xA0 => d1 as u64,
        _ => 0,
    };
    status as u64 | kind << 8
}

/// Bank select goes before program change, everything else after.
fn controller_rank(msg: u32) -> u8 {
    match (msg as u8 & 0xF0, (msg >> 8) as u8) {
        (0xB0, 0 | 32) => 0,
        (0xC0, _) => 1,
        _ => 2,
    }
}

impl Cursor {
    /// Position every track at `tick` (records before it are consumed), scanning
    /// tracks in parallel.
    pub(crate) fn seek(song: &SongData, tick: u64) -> SeekResult {
        let resume = song.seek.get().and_then(|index| index.resume(tick)).filter(|r| r.other.is_some());
        Self::seek_from(song, tick, resume.as_ref())
    }

    /// `seek`, starting from a seek index snapshot if given (which must have its `other` records).
    pub(crate) fn seek_from(song: &SongData, tick: u64, resume: Option<&crate::seek::Resume>) -> SeekResult {
        let midi = &song.midi;
        let per_track: Vec<_> = (0..midi.tracks.len())
            .into_par_iter()
            .map(|i| {
                let data = midi.track(i);
                let mut r = TrackReader::default();
                let mut active = Vec::new();
                let mut ctl: std::collections::HashMap<u64, (u64, u32, u32)> = Default::default();
                let mut sx = Vec::new();
                let mut seq = 0u32;
                let mut started = 0u64;
                let mut run = [0u8; 16];
                if let Some(resume) = resume {
                    r = resume.readers[i];
                    // Long notes from before the snapshot that are still sounding, then what it
                    // did to the controllers.
                    for long in resume.long[i].iter().take_while(|n| n.tick < resume.before) {
                        let end = long.dur().map(|d| long.tick + d as u64);
                        if end.map_or(true, |e| e > tick) { active.push((long.ch, long.key, long.vel, end)); }
                    }
                    for &(t, rec) in resume.other.unwrap()[i].iter().take_while(|(t, _)| *t < resume.before) {
                        seq += 1;
                        match rec {
                            Record::Sysex { status, at, len } => sx.push((t, seq, SysexRef { status, at, len })),
                            Record::Other { status, d1, d2 } => { ctl.insert(controller_key(status, d1, t), (t, seq, pack_short(status, d1, d2))); }
                            Record::Note { .. } => {}
                        }
                    }
                }
                loop {
                    let mut n = r;
                    match n.next(data) {
                        Some((t, rec)) if t < tick => {
                            r = n;
                            if let Record::Note { ch, key, vel, dur } = rec {
                                started += 1;
                                let end = dur.map(|d| t + d as u64);
                                if end.map_or(true, |e| e > tick) {
                                    active.push((ch, key, vel, end));
                                } else if let Some((.., n)) = r.same_tick_run(data, &mut run) {
                                    started += n as u64; // the plain notes behind it share its tick and length
                                }
                            } else if let Record::Sysex { status, at, len } = rec {
                                seq += 1;
                                sx.push((t, seq, SysexRef { status, at, len }));
                            } else if let Record::Other { status, d1, d2 } = rec {
                                seq += 1;
                                ctl.insert(controller_key(status, d1, t), (t, seq, pack_short(status, d1, d2)));
                            }
                        }
                        _ => break,
                    }
                }
                (r, active, started, ctl, sx)
            })
            .collect();

        let mut res = SeekResult {
            cursor: Cursor {
                readers: Vec::with_capacity(midi.tracks.len()),
                offs: Offs::new(),
            },
            chase: Vec::new(),
            started: resume.map_or(0, |r| r.started),
            controllers: Vec::new(),
            sysex: Vec::new(),
        };
        let mut sysex: Vec<(u64, usize, u32, SysexRef)> = Vec::new();
        // key -> (tick, track, order in track, message): the latest wins.
        let mut latest: std::collections::HashMap<u64, (u64, usize, u32, u32)> = Default::default();
        for (i, (r, active, started, ctl, sx)) in per_track.into_iter().enumerate() {
            res.cursor.readers.push(r);
            res.started += started * midi.track_copies[i];
            sysex.extend(sx.into_iter().map(|(t, n, x)| (t, i, n, x)));
            for (key, (t, n, msg)) in ctl {
                let e = latest.entry(key).or_insert((t, i, n, msg));
                if (t, i, n) >= (e.0, e.1, e.2) {
                    *e = (t, i, n, msg);
                }
            }
            for (ch, key, vel, end) in active {
                res.chase.push(pack_short(0x90 | ch, key, vel));
                if let Some(e) = end {
                    res.cursor.offs.push(e, ch, key);
                }
            }
        }
        // SysEx from the last reset on; what the controllers did before it is undone.
        sysex.sort_unstable_by_key(|&(t, i, n, _)| (t, i, n));
        let reset = sysex.iter().rposition(|x| is_reset(midi.sysex(x.3.at, x.3.len)));
        let from = reset.unwrap_or(0).max(sysex.len().saturating_sub(CHASE_SYSEX));
        if let Some(r) = reset {
            let tick = sysex[r].0;
            latest.retain(|_, v| v.0 >= tick);
        }
        for (k, &(.., x)) in sysex[from..].iter().enumerate() {
            res.controllers.push(sysex_marker(k));
            res.sysex.push(x);
        }
        let mut ctl: Vec<_> = latest.into_values().collect();
        ctl.sort_unstable_by_key(|&(t, i, n, msg)| (controller_rank(msg), t, i, n));
        res.controllers.extend(ctl.into_iter().map(|(.., msg)| msg));
        res
    }
}

/// A slot per channel and key (keys are 8 bits: 256-key files).
const SLOTS: usize = 16 * 256;

/// What to do with a due note-off of a sent note.
#[derive(Debug, PartialEq)]
enum OffAction {
    Send,
    /// Skipped notes were merged into this one; keep it sounding until this tick.
    Postpone(u64),
    /// A merged note never ends, so neither does this one.
    Hold,
}

/// What sending costs, for `Skipper::regulate` to budget with.
#[derive(Clone, Copy)]
struct Costs {
    /// Time in the synth per message sent (ns).
    synth_ns: f32,
    /// Our own time per note decoded (ns).
    engine_ns: f32,
    /// Messages sent per note sent (its note-off, and events riding along).
    msgs_per_note: f32,
    /// Song time runs this much faster than the wall clock.
    speed: f64,
}

impl Default for Costs {
    fn default() -> Self {
        Self { synth_ns: 100.0, engine_ns: 20.0, msgs_per_note: 2.0, speed: 1.0 }
    }
}

/// Smart note skipping for synths that can't keep up.
///
/// Every few ms the skipper works out how many notes per second the thread can send
/// (its time, minus what decoding takes, over what the synth charges per note) and
/// compares that with the notes the song asks for, counted per channel+key. When the
/// song asks for more, every key gets the same minimum re-strike interval, the one at
/// which the keys together just fit: a key played less often than that is never
/// touched, a key hammered faster is thinned to that rate. A note-on that re-strikes
/// a key sooner than the interval is skipped:
/// - If the key is still sounding, the skipped note is merged into it: the sounding
///   note's note-off is postponed to the skipped note's end, so sustain isn't chopped.
/// - A note on a silent key is only skipped if it's also short (shorter than the
///   interval); longer notes are always played.
/// - Controllers, pitch bend etc. and note-offs of sent notes are never dropped, so
///   nothing gets stuck, and every key keeps sounding at a bounded rate.
///
/// The cost model can be off (a synth's price per message varies with its load), so
/// lag behind the clock scales the budget down, and on-time playback scales it back up.
struct Skipper {
    /// Minimum time between note-ons on one channel+key; 0 = send everything.
    interval_us: u64,
    /// Per slot, together so that a note touches one cache line.
    keys: Box<[KeyState; SLOTS]>,
    /// Note-ons per slot since the last `regulate`, sent or not.
    demand: Box<[u32; SLOTS]>,
    /// Note-ons per second per slot, smoothed: up at once, down slowly.
    rate: Box<[f32; SLOTS]>,
    limit_nps: u32,
    /// Off: never skip (interval stays 0).
    enabled: bool,
    /// Collapse stacks (0 = off): the interval never drops below this, so a channel+key is
    /// struck at most this often (us) and quicker re-strikes merge into the sounding voice.
    /// A fixed per-key gap thins dense and light passages alike, where a fixed NPS limit
    /// needs retuning as density changes (it is shared by however many keys are busy).
    /// Independent of `enabled`.
    collapse_us: u64,
    window_start: Instant,
    /// Scales the time budget: lower when behind the clock.
    gain: f32,
    /// The lag at the last update, and updates in a row on time (recovery speeds up with it).
    prev_lag_us: u64,
    calm: u32,
    /// Skipped since the telemetry last took it.
    skipped: u32,
}

/// A slot's state in the `Skipper`.
#[derive(Clone, Copy)]
struct KeyState {
    /// Time of the last sent note-on (u64::MAX = none yet).
    last_on_us: u64,
    /// Sent note-ons not yet turned off.
    sounding: u32,
    /// Tick the sounding note must last until to cover merged notes (0 = none).
    hold_until: u64,
}

impl KeyState {
    const NEW: Self = Self { last_on_us: u64::MAX, sounding: 0, hold_until: 0 };
}

impl Skipper {
    const NEVER: u64 = u64::MAX;
    /// How much of the thread's time to plan on using; the rest absorbs jitter.
    const UTILIZATION: f32 = 0.9;
    /// The part of that left for sending when decoding would take all of it.
    const SENDING_LEAST: f32 = 0.25;
    /// Seconds between budget updates.
    const STEP: f32 = 0.004;

    fn new(limit_nps: u32, enabled: bool) -> Self {
        Self {
            enabled,
            collapse_us: 0,
            interval_us: 0,
            keys: Box::new([KeyState::NEW; SLOTS]),
            demand: Box::new([0; SLOTS]),
            rate: Box::new([0.0; SLOTS]),
            limit_nps,
            window_start: Instant::now(),
            gain: 1.0,
            prev_lag_us: 0,
            calm: 0,
            skipped: 0,
        }
    }

    fn slot(ch: u8, key: u8) -> usize {
        (ch as usize & 0x0F) * 256 + key as usize
    }

    /// Decide whether to send a note-on at `time_us`. `end` is its end tick (None =
    /// never released) and `dur_us` its length.
    #[inline]
    fn note_on(&mut self, slot: usize, time_us: u64, end: Option<u64>, dur_us: u64) -> bool {
        self.demand[slot] += 1;
        let k = &mut self.keys[slot];
        let too_soon = k.last_on_us != u64::MAX && time_us.saturating_sub(k.last_on_us) < self.interval_us;
        if too_soon {
            if k.sounding > 0 {
                let end = end.unwrap_or(Self::NEVER);
                k.hold_until = k.hold_until.max(end);
                self.skipped += 1;
                return false;
            }
            if end.is_some() && dur_us < self.interval_us {
                self.skipped += 1;
                return false;
            }
        }
        k.last_on_us = time_us;
        k.sounding += 1;
        true
    }

    /// A sent note's note-off is due at `tick`.
    #[inline]
    fn note_off(&mut self, slot: usize, tick: u64) -> OffAction {
        let k = &mut self.keys[slot];
        let hold = k.hold_until;
        if k.sounding == 1 && hold > tick {
            k.hold_until = 0;
            if hold == Self::NEVER {
                return OffAction::Hold;
            }
            return OffAction::Postpone(hold);
        }
        k.sounding = k.sounding.saturating_sub(1);
        if k.sounding == 0 {
            k.hold_until = 0;
        }
        OffAction::Send
    }

    /// The state of a channel's keys, and their demand.
    fn channel(&mut self, ch: u8) -> (&mut [KeyState; 256], &mut [u32; 256]) {
        let at = Self::slot(ch, 0);
        ((&mut self.keys[at..at + 256]).try_into().unwrap(), (&mut self.demand[at..at + 256]).try_into().unwrap())
    }

    /// `note_on` for a bulk run while nothing is skipped (`interval_us` is 0): all are sent.
    #[inline]
    fn run_on(&mut self, ch: u8, keys: &[u8], time_us: u64) {
        let (states, demand) = self.channel(ch);
        for &key in keys {
            demand[key as usize] += 1;
            let k = &mut states[key as usize];
            k.last_on_us = time_us;
            k.sounding += 1;
        }
    }

    /// `note_off` for a bulk run, if all of them are to be sent: false (and nothing done) when
    /// merged notes hold one of the keys.
    #[inline]
    fn run_off(&mut self, ch: u8, keys: &[u8]) -> bool {
        let (states, _) = self.channel(ch);
        if keys.iter().any(|&key| states[key as usize].hold_until != 0) {
            return false;
        }
        for &key in keys {
            let k = &mut states[key as usize];
            k.sounding = k.sounding.saturating_sub(1);
        }
        true
    }

    /// Set the re-strike interval for the notes the song is asking for, given how far
    /// behind the clock sending is (`lag_us`) and what sending costs. Does nothing
    /// until `STEP` has passed since the last time.
    fn regulate(&mut self, lag_us: u64, now: Instant, costs: Costs) {
        let floor = self.collapse_us;
        if !self.enabled {
            self.interval_us = floor;
            return;
        }
        let elapsed = now.saturating_duration_since(self.window_start).as_secs_f32();
        if elapsed < Self::STEP {
            return;
        }
        self.window_start = now;
        let mut asked = 0.0;
        for (rate, n) in self.rate.iter_mut().zip(self.demand.iter_mut()) {
            let new = *n as f32 / elapsed;
            *rate = if new > *rate { new } else { *rate * 0.9 + new * 0.1 };
            *n = 0;
            asked += *rate;
        }
        // Cut only while the lag grows: a backlog that is draining was already cut for,
        // and cutting on until it's gone winds the budget far below what the synth takes.
        // On time, recovery speeds up the longer it lasts (to x1.05 per step after 0.1 s).
        let growing = lag_us > self.prev_lag_us;
        self.prev_lag_us = lag_us;
        self.calm = if lag_us < 1_000 { self.calm + 1 } else { 0 };
        self.gain = match lag_us {
            8_001.. if growing => (self.gain * 0.85).max(0.05),
            2_001.. if growing => self.gain * 0.98,
            0..1_000 => (self.gain * (1.0 + 0.002 * self.calm.min(25) as f32)).min(1.3),
            _ => self.gain,
        };
        // Decoding runs on a thread of its own, so however much there is to decode, some of the
        // time goes to sending: without that a dense enough song falls nearly silent. A third of
        // what decoding takes, that is, up to `SENDING_LEAST`: not less for any lag (see `gain`),
        // which then is decoding's, and sending less doesn't make that faster.
        let decode_ns = asked * costs.engine_ns;
        let least_ns = (decode_ns / 3.0).min(1e9 * Self::UTILIZATION * Self::SENDING_LEAST);
        let budget_ns = (1e9 * Self::UTILIZATION * self.gain - decode_ns).max(least_ns);
        let mut can_send = (budget_ns / (costs.msgs_per_note.max(1.0) * costs.synth_ns).max(1.0)).max(2_000.0);
        if self.limit_nps != 0 {
            can_send = can_send.min(self.limit_nps as f32);
        }
        // Once limiting, stay until the demand is clearly under, so it doesn't flap.
        let slack = if self.interval_us > floor { 0.9 } else { 1.0 };
        if asked <= can_send * slack {
            self.interval_us = floor;
            return;
        }
        let per_key = fair_share(&self.rate[..], can_send);
        // Wall-clock rate to a song-time interval.
        let interval = 1e6 / per_key.max(1.0) as f64 * costs.speed;
        self.interval_us = (interval as u64).clamp(100, 500_000).max(floor);
    }

    /// Forget all per-key state (after a seek or output change); `chase` are the
    /// note-ons sent to restore the sound at `time_us`.
    fn reset(&mut self, chase: &[u32], time_us: u64) {
        let (gain, collapse_us) = (self.gain, self.collapse_us);
        *self = Self::new(self.limit_nps, self.enabled);
        (self.gain, self.collapse_us) = (gain, collapse_us);
        for &msg in chase {
            let slot = Self::slot(msg as u8, (msg >> 8) as u8);
            self.keys[slot].sounding += 1;
            self.keys[slot].last_on_us = time_us;
        }
    }
}

/// The rate `c` at which `sum(min(rate, c)) == budget`: each key gets what it asks for
/// up to `c`. (If everything fits, the largest rate.)
fn fair_share(rates: &[f32], budget: f32) -> f32 {
    let (mut lo, mut hi) = (0.0f32, rates.iter().copied().fold(0.0, f32::max));
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        let sum: f32 = rates.iter().map(|&r| r.min(mid)).sum();
        if sum > budget {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    lo
}

/// Where `Engine::play` stops: before the first tick at or after `us`, after the tick that
/// brings the batch to `msgs` messages, and inside a tick that brings it to `part`.
#[derive(Clone, Copy)]
struct Until {
    us: u64,
    msgs: usize,
    part: usize,
}

/// The playback thread's hot path: turns ticks into MIDI messages. Free of clocks,
/// channels and synth calls, so it can be benchmarked on its own.
struct Engine {
    song: Arc<SongData>,
    offs: Offs,
    /// The tracks' records, in the order they are played.
    pages: Pages,
    skipper: Skipper,
    notes_played: u64,
    notes_this_second: u64,
    /// Notes left out because their track repeats an earlier one, since last taken.
    repeats_skipped: u64,
    /// Notes decoded and notes sent, ever (the cost model takes differences).
    decoded: u64,
    sent: u64,
    polyphony: u32,
    peak_polyphony: u32,
    /// The SysEx messages whose markers are in the batch being built (see `SysexRef`).
    sysex: Vec<SysexRef>,
    /// The tick `play` has left unfinished, and whether it is past the note-offs (any
    /// due at the tick then are of its own zero-length notes, for the next call).
    part: Option<u64>,
    offs_done: bool,
    /// Notes' slots split over threads (see `par`); while set, note-offs and the skipper's
    /// per-slot state live there instead of in `offs` and `skipper`.
    par: Option<par::Parallel>,
    /// Note-offs at the start of the last `process_tick`'s messages (they go first).
    off_count: usize,
}

impl Engine {
    fn new(song: Arc<SongData>, cur: Cursor, skipper: Skipper) -> Self {
        Self {
            par: None,
            off_count: 0,
            pages: Pages::here(&song, cur.readers),
            offs: cur.offs,
            song,
            skipper,
            notes_played: 0,
            notes_this_second: 0,
            repeats_skipped: 0,
            decoded: 0,
            sent: 0,
            polyphony: 0,
            peak_polyphony: 0,
            sysex: Vec::new(),
            part: None,
            offs_done: false,
        }
    }

    /// Go on from another position. (The reader thread, if any, is left behind.)
    fn restart(&mut self, cur: Cursor) {
        self.par = None; // its tracks and slots are the old position's
        self.part = None;
        self.pages = Pages::here(&self.song, cur.readers);
        self.offs = cur.offs;
    }

    /// Read the tracks on a thread of their own from now on.
    fn read_ahead(&mut self) {
        self.pages.read_ahead(&self.song);
    }

    /// The next tick with anything due, in either mode (the same one again while it is
    /// unfinished). The note-offs then stand there, so that every one added is at or after it.
    fn next_tick(&mut self) -> Option<u64> {
        if self.part.is_some() {
            return self.part;
        }
        if let Some(par) = &self.par {
            return par.next_tick();
        }
        let t = self.pages.next_tick(&self.song);
        self.offs.next_below(t.unwrap_or(u64::MAX)).or(t)
    }

    /// Append the messages for `tick` (which plays at `target_us`, `us_per_tick` long)
    /// to `batch`: due note-offs first, so a key struck again on this tick isn't cut
    /// off, then every track's records at this tick.
    fn process_tick(&mut self, tick: u64, target_us: u64, us_per_tick: f32, batch: &mut Vec<u32>) {
        self.process_part(tick, target_us, us_per_tick, batch, usize::MAX);
    }

    /// `process_tick`, but stopping when `batch` has `most` messages (or up to `PART_OVER`
    /// more, with bulk runs); whether the tick is finished. If not, the next call carries on
    /// with it, and until it is, only `restart` may change the engine's position or mode.
    fn process_part(&mut self, tick: u64, target_us: u64, us_per_tick: f32, batch: &mut Vec<u32>, most: usize) -> bool {
        if self.next_tick() != Some(tick) {
            return true;
        }
        self.play(Until { us: u64::MAX, msgs: 0, part: most }, |_| (target_us, us_per_tick), batch, |_, _, _| {});
        self.part.is_none()
    }

    /// Append the messages of the next tick, whenever it is, and of those after it as far as
    /// `until` says. A tick carried on, or left unfinished, is the last. `time` gives a tick's
    /// time and length (us); `visit` gets each tick's time, where its messages end in `batch`,
    /// and whether it is finished.
    fn play(
        &mut self,
        until: Until,
        mut time: impl FnMut(u64) -> (u64, f32),
        batch: &mut Vec<u32>,
        mut visit: impl FnMut(u64, usize, bool),
    ) {
        debug_assert!(self.par.is_none());
        let resumed = self.part.take();
        let (mut offs_done, mut off_count) = if resumed.is_some() { (self.offs_done, self.off_count) } else { (false, 0) };
        let (song, offs, pages, skipper) = (&*self.song, &mut self.offs, &mut self.pages, &mut self.skipper);
        let interval = skipper.interval_us;
        // All of this is counted here and added up at the end.
        let (mut decoded, mut played, mut sent) = (0u64, 0u64, 0u64);
        let (mut poly, mut peak) = (self.polyphony, self.peak_polyphony);
        // The tick of the next entry.
        let mut next = pages.next_tick(song);
        let mut going = false;
        loop {
            let Some(tick) = resumed.or_else(|| offs.next_below(next.unwrap_or(u64::MAX)).or(next)) else { break };
            let (target_us, us_per_tick) = time(tick);
            if going && target_us >= until.us {
                break;
            }
            let first = batch.len();
            let mut whole = true;

            // Note-offs due now go first, so a key struck again on this tick isn't cut off.
            macro_rules! off {
                ($ch:expr, $key:expr) => {{
                    let (ch, key): (u8, u8) = ($ch, $key);
                    match skipper.note_off(Skipper::slot(ch, key), tick) {
                        OffAction::Send => {
                            poly = poly.saturating_sub(1);
                            batch.push(pack_short(0x80 | ch, key, 0));
                        }
                        OffAction::Postpone(t2) => offs.push(t2, ch, key),
                        OffAction::Hold => {}
                    }
                }};
            }
            while !offs_done {
                if batch.len() >= until.part && offs.any() {
                    whole = false;
                    break;
                }
                match offs.pop() {
                    None => offs_done = true,
                    Some(Off::Key(ch, key)) => off!(ch, key),
                    Some(Off::Run(from, n)) => {
                        for i in from..from + n as u32 {
                            let run = offs.run(i);
                            let keys = &run.keys[..run.n as usize];
                            if skipper.run_off(run.ch, keys) {
                                poly = poly.saturating_sub(run.n as u32);
                                batch.extend(keys.iter().map(|&key| pack_short(0x80 | run.ch, key, 0)));
                            } else {
                                for &key in keys {
                                    off!(run.ch, key);
                                }
                            }
                        }
                        offs.free(from, n);
                    }
                }
            }
            off_count += batch.len() - first;

            while whole && next == Some(tick) {
                if batch.len() >= until.part {
                    whole = false;
                    break;
                }
                let e = pages.page.entries[pages.at];
                if e.status & 0xF0 != 0x90 {
                    if e.status >= 0xF0 {
                        batch.push(sysex_marker(self.sysex.len()));
                        self.sysex.push(pages.page.sysex[e.at as usize]);
                    } else {
                        batch.push(pack_short(e.status, e.vel, e.n));
                    }
                    pages.at += 1;
                    next = pages.next_tick(song);
                    continue;
                }
                // A track standing for identical ones counts them; they are not played again.
                decoded += e.n as u64;
                played += e.n as u64 * song.midi.track_copies[e.track as usize];
                let ch = e.status & 0x0F;
                // (The note-off of a zero-length note lands on this tick: it's taken the next
                // time round, after this note-on, as in the file.)
                let end = e.dur.checked_sub(1).map(|d| tick + d as u64);
                let dur_us = if interval > 0 { (e.dur.saturating_sub(1) as f32 * us_per_tick) as u64 } else { 0 };
                let msg = |key: u8| pack_short(e.status, key, e.vel);
                let sent_now = if e.n == 1 {
                    let key = pages.page.keys[e.at as usize];
                    // A skipped note leaves nothing behind: no note-off, no polyphony.
                    let send = skipper.note_on(Skipper::slot(ch, key), target_us, end, dur_us);
                    if send {
                        batch.push(msg(key));
                        if let Some(end) = end {
                            offs.push(end, ch, key);
                        }
                    }
                    send as u32
                } else {
                    let mut run = OffRun { ch, n: e.n, keys: pages.page.keys16(e.at) };
                    if interval == 0 {
                        let keys = &run.keys[..e.n as usize];
                        skipper.run_on(ch, keys, target_us);
                        batch.extend(keys.iter().map(|&key| msg(key)));
                    } else {
                        run.n = 0;
                        for i in 0..e.n as usize {
                            let key = run.keys[i];
                            if skipper.note_on(Skipper::slot(ch, key), target_us, end, dur_us) {
                                batch.push(msg(key));
                                run.keys[run.n as usize] = key;
                                run.n += 1;
                            }
                        }
                    }
                    if let Some(end) = end {
                        offs.push_run(end, run);
                    }
                    run.n as u32
                };
                sent += sent_now as u64;
                poly += sent_now;
                pages.at += 1;
                next = pages.next_tick(song);
            }
            // (Entries only add to it.)
            peak = peak.max(poly);
            visit(target_us, batch.len(), whole);
            if !whole {
                self.part = Some(tick);
                break;
            }
            if resumed.is_some() || batch.len() >= until.msgs {
                break;
            }
            (offs_done, off_count, going) = (false, 0, true);
        }
        (self.offs_done, self.off_count) = (offs_done, off_count);
        (self.polyphony, self.peak_polyphony) = (poly, peak);
        self.decoded += decoded;
        self.notes_played += played;
        self.notes_this_second += played;
        self.repeats_skipped += played - decoded;
        self.sent += sent;
    }
}

/// For the benchmark: what the engine does with every note of `song`, offline and as fast
/// as it goes (no synth, no clock).
///
/// Returns (notes decoded, notes counting repeated tracks, a hash of every message) so a
/// change to the engine can be checked to leave its output as it was. `ENGINE_INTERVAL_US`
/// runs it with note skipping at that interval, `ENGINE_HASH` computes the hash (it costs time),
/// and `ENGINE_EXACT` keeps the serial engine's note-offs in their own order in it.
pub fn bench_engine(song: &Arc<SongData>) -> (u64, u64, u64, f64) {
    let secs = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<f64>().ok());
    let from = secs("ENGINE_FROM_S").map_or(0, |s| song.tempo.time_to_tick((s * 1e6) as u64));
    let cur = Cursor::seek(song, from).cursor;
    let readers = cur.readers.clone();
    let mut eng = Engine::new(song.clone(), cur, Skipper::new(0, true));
    if std::env::var_os("ENGINE_TRACKS").is_some() {
        let n = song.midi.tracks.len();
        let stop = secs("ENGINE_STOP_S").map_or(u64::MAX, |s| song.tempo.time_to_tick((s * 1e6) as u64));
        let counts: Vec<(usize, u64)> = (0..n).into_par_iter().map(|i| {
            let mut r = readers[i];
            let d = song.midi.track(i);
            let mut c = 0u64;
            while let Some(_) = r.next_before(d, stop) { c += 1; }
            (i, c)
        }).collect();
        eprintln!("{} tracks, copies {:?}", n, &song.midi.track_copies[..n.min(40)]);
        let mut sorted = counts.clone(); sorted.sort_by_key(|x| std::cmp::Reverse(x.1));
        eprintln!("top: {:?}", &sorted[..sorted.len().min(40)]);
        eprintln!("total {}", counts.iter().map(|x| x.1).sum::<u64>());
    }
    let started = Instant::now();
    eng.skipper.interval_us = std::env::var("ENGINE_INTERVAL_US").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let hash = std::env::var_os("ENGINE_HASH").is_some();
    let (mut batch, mut h) = (Vec::new(), 0xcbf29ce484222325u64);
    // `ENGINE_THREADS=n` runs the engine of `par` on n threads, in windows of
    // `ENGINE_WINDOW_TICKS` (or 6) ticks; its messages are the serial engine's, except that
    // the note-offs of a tick are by slot (the hash puts the serial ones in that order too).
    // `ENGINE_FROM_S` and `ENGINE_STOP_S` (seconds) run only part of the song.
    let threads: usize = std::env::var("ENGINE_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let stop = secs("ENGINE_STOP_S").map_or(u64::MAX, |s| song.tempo.time_to_tick((s * 1e6) as u64));
    let mut feed = |batch: &[u32]| {
        if hash { for &m in batch { h = (h ^ m as u64).wrapping_mul(0x100000001b3); } }
    };
    if threads > 0 {
        let span: u64 = std::env::var("ENGINE_WINDOW_TICKS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(6);
        eng.enter_parallel(threads);
        // Time follows the tick (1 tick = 1 ms), as below.
        let time = |tick: u64, _seg: &mut usize| (tick * 1000, 1000.0f32);
        let mut ends = Vec::new();
        while let Some(first) = eng.next_tick().filter(|&t| t < stop) {
            batch.clear();
            ends.clear();
            eng.process_window(song, first.saturating_add(span.max(1)), &time, &mut batch, &mut ends);
            feed(&batch);
        }
    } else {
        // `ENGINE_PIPE` reads the tracks on a thread of their own (see `pages`).
        if std::env::var_os("ENGINE_PIPE").is_some() {
            eng.read_ahead();
        }
        // The hash without `ENGINE_EXACT` sorts each tick's note-offs, so it goes tick by tick.
        let sorted = hash && std::env::var_os("ENGINE_EXACT").is_none();
        while let Some(tick) = eng.next_tick().filter(|&t| t < stop) {
            batch.clear();
            if !sorted {
                let until = Until { us: stop.saturating_mul(1000), msgs: MAX_SLICE_MSGS, part: usize::MAX };
                eng.play(until, |t| (t * 1000, 1000.0), &mut batch, |_, _, _| {});
                feed(&batch);
                continue;
            }
            // Time follows the tick (1 tick = 1 ms) so a skip interval means something.
            eng.process_tick(tick, tick * 1000, 1000.0, &mut batch);
            batch[..eng.off_count].sort_unstable_by_key(|&m| Skipper::slot(m as u8, (m >> 8) as u8));
            feed(&batch);
        }
    }
    let secs = started.elapsed().as_secs_f64();
    if let Some(par) = &eng.par {
        let t = &par.spent;
        eprintln!("stages (s): parse {:.2}, decide {:.2}, collect {:.2}, emit {:.2}; sent {}",
            t[0].as_secs_f64(), t[1].as_secs_f64(), t[2].as_secs_f64(), t[3].as_secs_f64(), eng.sent);
        let (c, p) = eng.busy();
        eprintln!("busy: chunks {:.2?}, partitions {:.2?}", c, p);
    }
    (eng.decoded, eng.notes_played, h, secs)
}

/// Walks the song from `from_us` to `to_us` in song time, with no clock and no skipping, for
/// rendering to a file. `sink(us, msgs)` gets every tick's messages in order: first the state at
/// `from_us` (controllers, then the notes already sounding), then each tick that has anything
/// due, at its exact song time. `msgs` are short messages only; SysEx is left out and counted
/// in the return value (the offline synth takes none). Notes still sounding at `to_us` get
/// an all-notes-off there. Returns the number of SysEx messages left out.
pub fn walk_song(song: &Arc<SongData>, from_us: u64, to_us: u64, mut sink: impl FnMut(u64, &[u32])) -> u64 {
    let tempo = &song.tempo;
    let from_tick = tempo.time_to_tick(from_us);
    let seek = Cursor::seek(song, from_tick);
    let (controllers, chase) = (seek.controllers, seek.chase);
    let mut eng = Engine::new(song.clone(), seek.cursor, Skipper::new(0, true));
    let mut left_out = 0u64;
    let mut shorts = Vec::new();
    let only_short = |msgs: &[u32], left_out: &mut u64, shorts: &mut Vec<u32>| {
        shorts.clear();
        shorts.extend(msgs.iter().copied().filter(|&m| {
            let sysex = m as u8 == 0xF0;
            *left_out += sysex as u64;
            !sysex
        }));
    };
    only_short(&controllers, &mut left_out, &mut shorts);
    sink(from_us, &shorts);
    sink(from_us, &chase);

    let (mut batch, mut seg) = (Vec::new(), 0usize);
    while let Some(tick) = eng.next_tick() {
        let us = tempo.tick_to_time_with_cache(tick, &mut seg);
        if us >= to_us {
            break;
        }
        batch.clear();
        eng.process_tick(tick, us, 0.0, &mut batch);
        only_short(&batch, &mut left_out, &mut shorts);
        if !shorts.is_empty() {
            sink(us, &shorts);
        }
    }
    // Cut off at `to_us`: release what is still sounding.
    if eng.next_tick().is_some() {
        let all_off: Vec<u32> = (0..16u8).map(|ch| pack_short(0xB0 | ch, 123, 0)).collect();
        sink(to_us, &all_off);
    }
    left_out
}

/// Messages due over a short stretch of song time, decoded ahead by the decoder thread
/// and sent to the synth by the player thread when their time comes.
#[derive(Default)]
struct Slice {
    /// Bumped by every seek; slices of an older epoch are stale and dropped.
    epoch: u32,
    /// Song time of its first tick.
    first_us: u64,
    /// The song has no more events after this (it carries none itself).
    end: bool,
    /// It carries on with the tick the slice before it ended in (and holds nothing after it).
    resumed: bool,
    msgs: Vec<u32>,
    sysex: Vec<SysexRef>,
    /// With timestamps on: each tick's time after `first_us` (song µs) and where in `msgs`
    /// its messages end.
    times: Vec<(u32, u32)>,
    ticks: u32,
    /// What the decoder spent on it.
    own: Duration,
    /// Notes decoded and notes not played since the previous slice.
    notes: u64,
    skipped: u64,
    /// The engine's counters after it.
    notes_played: u64,
    polyphony: u32,
    peak_polyphony: u32,
}

/// What the decoder thread is told besides decoding on.
enum ToDecoder {
    /// Continue from `cursor` (see `Cursor::seek`); `chase` is what was sent to restore the
    /// sound, for the skipper and the polyphony.
    Seek { epoch: u32, cursor: Cursor, chase: Vec<u32>, started: u64, time_us: u64 },
    SynthLimit(u32),
    Skipping(bool),
    Collapse(u64),
}

/// What the sender tells the decoder, for the skipper's budget.
struct Feedback {
    /// How far behind the clock the last send was (wall µs).
    lag_us: std::sync::atomic::AtomicU64,
    /// Time in the synth per message (ns, f32 bits).
    synth_ns: std::sync::atomic::AtomicU32,
    /// How far ahead of the clock to decode (wall µs).
    ahead_us: std::sync::atomic::AtomicU64,
    /// Slices carry their ticks' times.
    timed: std::sync::atomic::AtomicBool,
    /// Messages decoded and not yet taken by the sender.
    queued: std::sync::atomic::AtomicU64,
    /// The decoder thread, parked while `queued` is over its limit, and woken by
    /// the sender as it takes slices (`take`).
    decoder: std::sync::OnceLock<thread::Thread>,
    parked: AtomicBool,
}

impl Feedback {
    /// The sender took a slice of `msgs` messages.
    fn take(&self, msgs: usize) {
        self.queued.fetch_sub(msgs as u64, Ordering::SeqCst);
        if self.parked.load(Ordering::SeqCst) {
            if let Some(t) = self.decoder.get() {
                t.unpark();
            }
        }
    }
}

/// Playback threads run well above normal. A synth that renders on every core at normal
/// priority (SVMS does) otherwise shares the CPU evenly with the player, and the player's
/// sends wait a scheduler slice or two (10-30 ms) behind its render threads. All of them run
/// as high: SVMS has a few threads at this priority too, and one level below them the decoder
/// lost those slices instead, half a second of them in DYHTM's densest second. The player needs
/// little CPU, so running above the render threads costs the synth next to nothing.
#[cfg(windows)]
pub(crate) fn raise_thread_priority() {
    use winapi::um::processthreadsapi::{GetCurrentThread, SetThreadPriority};
    use winapi::um::winbase::THREAD_PRIORITY_HIGHEST;
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST as i32) };
}

#[cfg(not(windows))]
pub(crate) fn raise_thread_priority() {}

/// Decoded song time is kept this far ahead of the clock (wall µs): enough that a slice
/// is ready when its time comes, little enough that the skipper sees what's happening
/// now rather than the future.
const AHEAD_US: u64 = 3_000;
/// With timestamps: slices go to the synth this far ahead of their time (wall µs). A
/// seek or stop waits this long for what was already handed over to play out. The lead
/// rides out stalls on the player's side (a busy CPU, a slow slice): at 4 ms, DYHTM's
/// densest stretch at 650k voices still reached the synth late thousands of times; at
/// 50 ms it never did.
const TIMED_LEAD_US: u64 = 50_000;
/// Decoded messages waiting for the sender at most, so that when it falls behind the
/// skipper hears about it soon.
const MAX_QUEUED_MSGS: u64 = 4 * MAX_SLICE_MSGS as u64;
/// The same in the middle of a divided tick. It has thousands of parts, and on a busy machine a
/// thread that waits for the other can lose a scheduler slice each time: this many at once.
const MAX_QUEUED_PARTS: u64 = 16 * MAX_PART_MSGS as u64;
/// Song time one slice may cover.
const SLICE_SPAN_US: u64 = 500;
/// Most messages in a slice, so a long backlog doesn't hold up the synth for long
/// before the first of them is heard. (Ticks aren't divided for this.)
const MAX_SLICE_MSGS: usize = 1 << 13;
/// Most messages of one tick in a slice: a tick with more takes several, so that the first are
/// sent while the rest are decoded. DYHTM has a tick of 92 M notes. With the `PART_OVER` that
/// may come on top it is two of the pieces the messages are sent in (`output::PIECE`): a short
/// one left over is no good to a synth that looks for copies of a note in each.
const MAX_PART_MSGS: usize = 2 * crate::output::PIECE - PART_OVER;
/// How far over its limit `Engine::process_part` may go.
const PART_OVER: usize = 16 * RUNS_MOST as usize;
/// Slices in flight at most.
const SLICES_IN_FLIGHT: usize = 32;

/// The decoding half of playback: turns the song into `Slice`s a little ahead of the
/// clock, so that decoding overlaps with the synth calls of the thread sending them.
struct Decoder {
    song: Arc<SongData>,
    eng: Engine,
    cmds: Receiver<ToDecoder>,
    out: Sender<Slice>,
    /// Emptied slices to reuse.
    spare: Receiver<Slice>,
    clock: Arc<PlaybackClock>,
    feedback: Arc<Feedback>,
    epoch: u32,
    costs: Costs,
    seg_idx: usize,
    /// The end of the song was reported (until the next seek).
    ended: bool,
    /// Threads the engine may use when decoding falls behind the clock (0 = never), and when
    /// to use them.
    threads: usize,
    mode: ModeSwitch,
    /// The tracks are read on a thread of their own (see `pages`) while serial.
    reader: bool,
    ends: Vec<(u64, u32)>,
    /// Since the last finished tick: the notes decoded and sent before it, and the time and
    /// messages of the slices since.
    since: (u64, u64, Duration, usize),
    /// What the synth really charges per message (ns), learned from how late it renders:
    /// a synth can take events in a few ns each and still need microseconds to sound them.
    render_ns: f32,
    /// Monitor reports in a row on time.
    render_calm: u32,
    synth_seq: u64,
    /// `KIM_SYNTH_FEEDBACK=0` turns the learning off.
    learn_render: bool,
}

/// Threads for the engine on this machine: it takes half the cores, which a weak machine
/// can't spare. `KIM_ENGINE_THREADS` overrides (0 = never).
fn engine_threads() -> usize {
    if let Some(n) = std::env::var("KIM_ENGINE_THREADS").ok().and_then(|v| v.parse().ok()) {
        return n;
    }
    let cores = thread::available_parallelism().map_or(1, |n| n.get());
    if cores >= 6 { (cores / 2).clamp(2, 8) } else { 0 }
}

/// Whether the engine reads the tracks on a thread of its own: it takes one core, which
/// a machine of 4 can spare. `KIM_ENGINE_READER` overrides (0 = never, 1 = always).
fn engine_reader() -> bool {
    match std::env::var("KIM_ENGINE_READER").as_deref() {
        Ok("0") => false,
        Ok("1") => true,
        _ => thread::available_parallelism().map_or(1, |n| n.get()) >= 4,
    }
}

/// Slices in a row the decoder is behind the clock before the engine goes parallel (once
/// it has measured what serial gets through, behind the clock for a whole `MEASURE_LOAD`).
const GO_PARALLEL_AFTER: u32 = 16;
/// The engine's speed is measured over this long, in either mode. While parallel, it goes
/// back to serial when the serial engine would have been busy less than `GO_SERIAL_LOAD`.
const MEASURE_LOAD: Duration = Duration::from_millis(250);
const GO_SERIAL_LOAD: f64 = 0.5;
/// Parallel found slower than serial (behind the clock all along, it decoded less than the
/// serial engine would have): it isn't tried again for this long, twice as long each time
/// up to `HOLD_OFF_MOST`, until the next seek.
const HOLD_OFF_FIRST: Duration = Duration::from_secs(1);
const HOLD_OFF_MOST: Duration = Duration::from_secs(8);
/// Measuring periods in a row parallel, at most: then serial again for a while, which
/// measures its speed anew (the song may have changed since).
const PROBE_SERIAL_AFTER: u32 = 16;

/// Pending note-offs above which the engine stays in its mode: a switch moves every one
/// (about 25 ns each), so with a 100 M-note chord it would cost seconds, more than either
/// mode can win back.
const SWITCH_MOST_PENDING: usize = 4_000_000;

/// When the engine goes parallel and back. Parallel only pays while one thread can't keep
/// up: its threads wake for every slice, which costs far more than a sparse slice's notes,
/// and the skipper reads that cost as the engine's price per note.
struct ModeSwitch {
    /// Slices in a row behind the clock.
    behind: u32,
    /// Since when the load is measured, the notes decoded by then, and whether every slice
    /// since was behind the clock.
    since: Instant,
    decoded: u64,
    all_behind: bool,
    /// No going parallel before this; the next hold-off.
    hold_until: Instant,
    hold: Duration,
    /// Measuring periods since going parallel.
    windows: u32,
    /// What a note cost serially (wall ns), from the last period behind the clock all along.
    serial_ns: Option<f64>,
}

impl ModeSwitch {
    fn new(now: Instant) -> Self {
        Self { behind: 0, since: now, decoded: 0, all_behind: true, hold_until: now, hold: HOLD_OFF_FIRST, windows: 0, serial_ns: None }
    }

    /// A switch has finished moving the engine's state over, or switching is held off
    /// (`SWITCH_MOST_PENDING`): measure from now, so neither the move (seconds with 100 M
    /// notes sounding) nor the held-off stretch is counted for the mode's next decision.
    fn settled(&mut self, now: Instant, decoded: u64) {
        (self.since, self.decoded, self.all_behind, self.behind) = (now, decoded, true, 0);
    }

    /// Before a slice: whether to go parallel (`Some(true)`) or serial (`Some(false)`), given
    /// the mode, whether the slice is behind the clock and the notes decoded ever.
    fn step(&mut self, parallel: bool, behind: bool, decoded: u64, now: Instant) -> Option<bool> {
        self.all_behind &= behind;
        let wall = now.saturating_duration_since(self.since);
        let measured = wall >= MEASURE_LOAD;
        let notes = decoded - self.decoded;
        if measured {
            (self.since, self.decoded) = (now, decoded);
        }
        if !parallel {
            self.behind = if behind { self.behind + 1 } else { 0 };
            if measured {
                // Behind all along, the engine was busy all along: its speed.
                self.serial_ns = (self.all_behind && notes > 0).then(|| wall.as_nanos() as f64 / notes as f64);
                self.all_behind = true;
            }
            if self.behind < GO_PARALLEL_AFTER || now < self.hold_until || self.serial_ns.is_none() {
                return None;
            }
            (self.behind, self.since, self.decoded, self.all_behind, self.windows) = (0, now, decoded, true, 0);
            return Some(true);
        }
        if !measured {
            return None;
        }
        let load = notes as f64 * self.serial_ns.unwrap_or(0.0) / wall.as_nanos() as f64;
        let slower = self.all_behind && load < 1.0;
        (self.all_behind, self.windows) = (true, self.windows + 1);
        if slower {
            self.hold_until = now + self.hold;
            self.hold = (self.hold * 2).min(HOLD_OFF_MOST);
        }
        let serial = slower || load < GO_SERIAL_LOAD || self.windows >= PROBE_SERIAL_AFTER;
        if serial {
            self.serial_ns = None; // measured anew before going parallel again
        }
        serial.then_some(false)
    }
}

/// How `Decoder::deliver` went.
enum Delivery {
    Sent,
    /// A seek came in meanwhile: the slice is stale.
    Seeked,
    /// The player has gone.
    Gone,
}

impl Decoder {
    fn spawn(
        song: Arc<SongData>,
        eng: Engine,
        clock: Arc<PlaybackClock>,
        feedback: Arc<Feedback>,
    ) -> (Sender<ToDecoder>, Receiver<Slice>, Sender<Slice>) {
        let (cmd_tx, cmds) = crossbeam_channel::unbounded();
        let (out, slices) = crossbeam_channel::bounded(SLICES_IN_FLIGHT);
        let (spare_tx, spare) = crossbeam_channel::bounded(SLICES_IN_FLIGHT * 2);
        let d = Decoder { song, eng, cmds, out, spare, clock, feedback, epoch: 0, costs: Costs::default(), seg_idx: 0, ended: false, threads: engine_threads(), reader: engine_reader(), mode: ModeSwitch::new(Instant::now()), ends: Vec::new(), since: Default::default(), render_ns: 0.0, render_calm: 0, synth_seq: 0, learn_render: std::env::var("KIM_SYNTH_FEEDBACK").map_or(true, |v| v != "0") };
        thread::Builder::new().name("player-decode".into()).spawn(move || {
            raise_thread_priority();
            d.run()
        }).expect("spawn decoder");
        (cmd_tx, slices, spare_tx)
    }

    /// Apply a command; true if it was a seek.
    fn apply(&mut self, cmd: ToDecoder) -> bool {
        match cmd {
            ToDecoder::Seek { epoch, cursor, chase, started, time_us } => {
                self.epoch = epoch;
                self.mode = ModeSwitch::new(Instant::now());
                self.eng.restart(cursor);
                self.eng.notes_played = started;
                self.eng.polyphony = chase.len() as u32;
                self.eng.peak_polyphony = self.eng.peak_polyphony.max(self.eng.polyphony);
                self.eng.notes_this_second = 0;
                self.eng.skipper.reset(&chase, time_us);
                if self.reader {
                    self.eng.read_ahead();
                }
                self.ended = false;
                true
            }
            ToDecoder::SynthLimit(limit) => {
                self.eng.skipper.limit_nps = limit;
                false
            }
            ToDecoder::Skipping(on) => {
                self.eng.skipper.enabled = on;
                false
            }
            ToDecoder::Collapse(us) => {
                self.eng.skipper.collapse_us = us;
                false
            }
        }
    }

    /// Apply the commands waiting: Ok(whether any was a seek), or Err if the player is gone.
    fn commands(&mut self) -> Result<bool, ()> {
        let mut seeked = false;
        loop {
            match self.cmds.try_recv() {
                Ok(cmd) => seeked |= self.apply(cmd),
                Err(crossbeam_channel::TryRecvError::Empty) => return Ok(seeked),
                Err(crossbeam_channel::TryRecvError::Disconnected) => return Err(()),
            }
        }
    }

    fn fresh(&mut self) -> Slice {
        let mut s = self.spare.try_recv().unwrap_or_default();
        s.msgs.clear();
        s.sysex.clear();
        s.times.clear();
        (s.end, s.ticks, s.own) = (false, 0, Duration::ZERO);
        s
    }

    /// Stamp a slice with the epoch and the engine's counters.
    fn stamp(&mut self, s: &mut Slice) {
        let eng = &mut self.eng;
        s.epoch = self.epoch;
        s.notes = std::mem::take(&mut eng.notes_this_second);
        s.skipped = std::mem::take(&mut eng.skipper.skipped) as u64 + std::mem::take(&mut eng.repeats_skipped);
        s.notes_played = eng.notes_played;
        s.polyphony = eng.polyphony;
        s.peak_polyphony = eng.peak_polyphony;
    }

    /// Hand a slice over, waiting for room while still taking commands.
    fn deliver(&mut self, mut slice: Slice) -> Delivery {
        loop {
            let msgs = slice.msgs.len() as u64;
            match self.out.send_timeout(slice, Duration::from_millis(1)) {
                Ok(()) => {
                    self.feedback.queued.fetch_add(msgs, Ordering::Relaxed);
                    return Delivery::Sent;
                }
                Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return Delivery::Gone,
                Err(crossbeam_channel::SendTimeoutError::Timeout(s)) => {
                    slice = s;
                    match self.commands() {
                        Ok(true) => return Delivery::Seeked,
                        Ok(false) => {}
                        Err(()) => return Delivery::Gone,
                    }
                }
            }
        }
    }

    /// Once per report from the synth's monitor: late and getting later means each message
    /// costs more than we thought (up quickly); on time lets the price drift back down.
    fn learn_render_cost(&mut self) {
        let seq = self.clock.synth_late_seq.load(Ordering::Acquire);
        if !self.learn_render || seq == self.synth_seq {
            return;
        }
        self.synth_seq = seq;
        let sender = self.costs.synth_ns;
        let from = self.render_ns.max(sender);
        let late = self.clock.synth_late_us.load(Ordering::Relaxed);
        self.render_calm = if late == 0 { self.render_calm + 1 } else { 0 };
        self.render_ns = match late {
            // On time: the longer it lasts, the faster the price comes down (x0.99 per
            // report at first, x0.8 after a second), so skipping eases off in about a
            // second instead of drifting down over ten.
            0 => self.render_ns * (1.0 - 0.01 * self.render_calm.min(20) as f32),
            1..=2_000 => self.render_ns, // late but catching up: leave the price alone
            2_001..=8_000 => from * 1.05,
            _ => from * 1.3,
        }
        .min(200_000.0);
    }

    fn run(mut self) {
        let _ = self.feedback.decoder.set(thread::current());
        // With a thread to spare, the tracks are read on it (see `pages`).
        if self.reader {
            self.eng.read_ahead();
        }
        let tempo = self.song.tempo.clone();
        loop {
            if self.commands().is_err() {
                return;
            }
            let Some(tick) = self.eng.next_tick() else {
                if !self.ended {
                    self.ended = true;
                    let mut slice = self.fresh();
                    self.stamp(&mut slice);
                    slice.end = true;
                    if let Delivery::Gone = self.deliver(slice) {
                        return;
                    }
                }
                match self.cmds.recv_timeout(Duration::from_millis(5)) {
                    Ok(cmd) => {
                        self.apply(cmd);
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                }
                continue;
            };
            let first_us = tempo.tick_to_time_with_cache(tick, &mut self.seg_idx);

            // Keep to the clock: no further ahead than `AHEAD_US`.
            let (_, now_us, speed) = self.clock.snapshot();
            let ahead = (self.feedback.ahead_us.load(Ordering::Relaxed) as f64 * speed) as u64;
            let resumed = self.eng.part.is_some();
            let most = if resumed { MAX_QUEUED_PARTS } else { MAX_QUEUED_MSGS };
            if self.feedback.queued.load(Ordering::Relaxed) > most {
                // Woken as soon as the sender takes a slice (a sleep here lasts far longer
                // than it asks on Windows, and the sender runs dry meanwhile).
                self.feedback.parked.store(true, Ordering::SeqCst);
                if self.feedback.queued.load(Ordering::SeqCst) > most {
                    thread::park_timeout(Duration::from_millis(1));
                }
                self.feedback.parked.store(false, Ordering::SeqCst);
                continue;
            }
            if first_us > now_us.saturating_add(ahead) {
                let wait = ((first_us - now_us - ahead) as f64 / speed) as u64;
                thread::sleep(Duration::from_micros(wait.clamp(200, 2_000)));
                continue;
            }
            // Behind the clock: the engine alone is not keeping up, so give it threads; back
            // to one once that would do. (Not in the middle of a tick.)
            let may_switch = self.threads > 0 && !resumed;
            if may_switch && self.eng.pending_offs() > SWITCH_MOST_PENDING {
                self.mode.settled(Instant::now(), self.eng.decoded);
            } else if may_switch {
                let parallel = self.eng.par.is_some();
                let switch = self.mode.step(parallel, first_us <= now_us, self.eng.decoded, Instant::now());
                match switch {
                    Some(true) => {
                        self.eng.enter_parallel(self.threads);
                    }
                    Some(false) => {
                        self.eng.leave_parallel();
                        if self.reader {
                            self.eng.read_ahead();
                        }
                    }
                    None => {}
                }
                if switch.is_some() {
                    self.mode.settled(Instant::now(), self.eng.decoded);
                }
            }

            let start = Instant::now();
            let mut slice = self.fresh();
            self.costs.speed = speed;
            self.costs.synth_ns = f32::from_bits(self.feedback.synth_ns.load(Ordering::Relaxed));
            let lag_us = self.feedback.lag_us.load(Ordering::Relaxed);
            self.learn_render_cost();
            self.costs.synth_ns = self.costs.synth_ns.max(self.render_ns);
            self.eng.regulate(lag_us, start, self.costs);
            if !resumed {
                self.since = (self.eng.decoded, self.eng.sent, Duration::ZERO, 0);
            }
            let timed = self.feedback.timed.load(Ordering::Relaxed);
            // Song time moves faster than wall time when sped up, and a slice is one send.
            let span = (SLICE_SPAN_US as f64 * speed.max(1.0)) as u64;
            (slice.first_us, slice.resumed) = (first_us, resumed);
            if self.eng.par.is_some() {
                let limit_us = (first_us + span).min(now_us.saturating_add(ahead));
                let end_tick = tempo.time_to_tick(limit_us).max(tick + 1);
                let time = |t: u64, seg: &mut usize| (tempo.tick_to_time_with_cache(t, seg), tempo.us_per_tick(*seg));
                self.ends.clear();
                self.eng.process_window(&self.song, end_tick, &time, &mut slice.msgs, &mut self.ends);
                slice.ticks += self.ends.len() as u32;
                if timed {
                    for &(t, end) in &self.ends {
                        let off = (tempo.tick_to_time_with_cache(t, &mut self.seg_idx) - first_us).min(u32::MAX as u64) as u32;
                        slice.times.push((off, end));
                    }
                }
            } else {
                let until = Until {
                    us: (first_us + span).min(now_us.saturating_add(ahead).saturating_add(1)),
                    msgs: MAX_SLICE_MSGS,
                    part: MAX_PART_MSGS,
                };
                let seg = &mut self.seg_idx;
                let time = |t: u64| {
                    let us = tempo.tick_to_time_with_cache(t, seg);
                    (us, tempo.us_per_tick(*seg))
                };
                self.eng.play(until, time, &mut slice.msgs, |us, end, whole| {
                    slice.ticks += whole as u32;
                    if timed {
                        slice.times.push(((us - first_us).min(u32::MAX as u64) as u32, end as u32));
                    }
                });
            }
            std::mem::swap(&mut self.eng.sysex, &mut slice.sysex);
            self.eng.sysex.clear();
            slice.own = start.elapsed();

            // What things cost, for the skipper's budget (only from slices big enough to
            // measure, and whole ticks: the note-offs of one come before its notes).
            self.since.2 += slice.own;
            self.since.3 += slice.msgs.len();
            let (decoded0, sent0, own, msgs) = self.since;
            let (decoded, sent) = ((self.eng.decoded - decoded0) as f32, (self.eng.sent - sent0) as f32);
            let ewma = |cost: &mut f32, sample: f32| *cost += 0.2 * (sample - *cost);
            if decoded >= 32.0 && self.eng.part.is_none() {
                ewma(&mut self.costs.engine_ns, own.as_nanos() as f32 / decoded);
            }
            if sent >= 32.0 && self.eng.part.is_none() {
                ewma(&mut self.costs.msgs_per_note, msgs as f32 / sent);
            }

            self.stamp(&mut slice);
            if let Delivery::Gone = self.deliver(slice) {
                return;
            }
        }
    }
}

pub struct Player {
    omni: Option<Arc<OmniMIDI>>,
    choice: OutputChoice,
    out: Output,
    synth_limit: u32,
    skipping: bool,
    collapse_us: u64,
    log_stats: bool,
    /// See `PlayerCommand::SetLongData`, and the scratch its bytes are built in.
    long_data: bool,
    stream_buf: Vec<u8>,
    /// Timestamped submission (SVMS): wanted, the latest time handed to the synth (its
    /// clock's ticks), and a scratch for the times of one slice.
    horizon: std::cell::Cell<u64>,
    stamps: Vec<(u64, u32)>,
    /// The clocks the last timed slice went by, for the rest of its tick (`Slice::resumed`).
    clocks: Option<Clocks>,
    cmd_rx: Receiver<PlayerCommand>,
    telemetry_tx: Latest<PlayerTelemetry>,
    stop: Arc<AtomicBool>,
    clock: Arc<PlaybackClock>,
    /// Passed to SVMS outputs: the clock, where its callback log goes (follows
    /// `log_stats`), and whether to submit through its batch API.
    svms: SvmsSetup,
}

impl Player {
    pub fn new(
        omni: Option<Arc<OmniMIDI>>,
        choice: OutputChoice,
        cmd_rx: Receiver<PlayerCommand>,
        telemetry_tx: Latest<PlayerTelemetry>,
        stop: Arc<AtomicBool>,
        clock: Arc<PlaybackClock>,
    ) {
        // The playback thread waits for each slice's time and sends it to the synth; a
        // decoder thread (see `Decoder`) keeps slices coming a few ms ahead, so seeks and
        // stops still take effect at once.
        thread::spawn(move || {
            raise_thread_priority();
            let mut player = Self {
                omni,
                choice,
                out: Output::Closed,
                synth_limit: 0,
                skipping: true,
                collapse_us: 0,
                log_stats: false,
                long_data: false,
                stream_buf: Vec::new(),
                horizon: Default::default(),
                stamps: Vec::new(),
                clocks: None,
                cmd_rx,
                telemetry_tx,
                stop,
                svms: SvmsSetup { clock: clock.clone(), log: Default::default(), batch: false, direct: true },
                clock,
            };
            player.run_loop();
        });
    }

    fn run_loop(&mut self) {
        let mut queued_song: Option<Arc<SongData>> = None;

        while !self.stop.load(Ordering::SeqCst) {
            let song = match queued_song.take() {
                Some(song) => song,
                None => match self.cmd_rx.recv() {
                    Ok(PlayerCommand::Play(song)) => song,
                    Ok(PlayerCommand::Stop) => {
                        self.all_notes_off();
                        self.out = Output::Closed;
                        self.clock.reset();
                        self.telemetry_tx
                            .send(PlayerTelemetry {
                                midi_path: "(none)".to_string(),
                                ..PlayerTelemetry::default()
                            })
                            .ok();
                        continue;
                    }
                    Ok(PlayerCommand::SetOutput(choice)) => {
                        self.choice = choice;
                        continue;
                    }
                    Ok(PlayerCommand::SetSynthLimit(limit)) => {
                        self.synth_limit = limit;
                        continue;
                    }
                    Ok(PlayerCommand::SetSkipping(on)) => {
                        self.skipping = on;
                        continue;
                    }
                    Ok(PlayerCommand::SetCollapse(us)) => {
                        self.collapse_us = us;
                        continue;
                    }
                    Ok(PlayerCommand::SetStatsLog(on)) => {
                        self.log_stats = on;
                        continue;
                    }
                    Ok(PlayerCommand::SetLongData(on)) => {
                        self.long_data = on;
                        continue;
                    }
                    Ok(PlayerCommand::SetSvmsBatch(on)) => {
                        self.svms.batch = on;
                        continue;
                    }
                    Ok(PlayerCommand::SetSvmsDirect(on)) => {
                        self.svms.direct = on;
                        continue;
                    }
                    // No song loaded yet; nothing to pause, resume or seek.
                    Ok(PlayerCommand::Halt) => {
                        self.panic();
                        continue;
                    }
                    Ok(PlayerCommand::Pause | PlayerCommand::Resume | PlayerCommand::Seek(_)) => {
                        continue
                    }
                    Err(_) => break,
                },
            };

            // Close the output after each song so it gets re-opened for the next one.
            queued_song = self.play_song(song);
            self.out = Output::Closed;
        }

        self.all_notes_off();
        self.out = Output::Closed;
    }

    /// Plays a song: this thread waits for each decoded slice's time and sends it to the
    /// synth; a `Decoder` thread keeps slices coming a little ahead of the clock. Seeks
    /// are scanned here, then handed to the decoder (slices from before it are dropped,
    /// by epoch), so seeks and stops still take effect at once.
    fn play_song(&mut self, song: Arc<SongData>) -> Option<Arc<SongData>> {
        if !self.out.is_open() {
            self.out = Output::open(&self.choice, self.omni.as_ref(), &self.svms);
        }
        self.out.prepare_song(song.midi.pitch_range.map_or(0, |r| r.1));

        const UI_UPDATE: Duration = Duration::from_millis(33);

        let tempo = &song.tempo;
        let duration_us = tempo.duration_us();
        let feedback = Arc::new(Feedback {
            lag_us: Default::default(),
            synth_ns: std::sync::atomic::AtomicU32::new(Costs::default().synth_ns.to_bits()),
            ahead_us: std::sync::atomic::AtomicU64::new(AHEAD_US),
            timed: Default::default(),
            queued: Default::default(),
            decoder: Default::default(),
            parked: Default::default(),
        });
        let mut timed_on = false;
        let mut skipper = Skipper::new(self.synth_limit, self.skipping);
        skipper.collapse_us = self.collapse_us;
        let eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, skipper);
        // Dropping `to_decoder` (when this returns) ends the decoder thread.
        let (to_decoder, slices, spare) = Decoder::spawn(song.clone(), eng, self.clock.clone(), feedback.clone());
        let mut epoch = 0u32;
        // The slice being waited for, and whether the decoder has run out of events.
        let mut waiting: Option<Slice> = None;
        let mut exhausted = false;
        let mut synth_ns = Costs::default().synth_ns;
        let mut acc = StatsAcc::new();
        let open_log = |on: bool| on.then(|| StatsLog::create(&song.path)).and_then(|r| {
            r.map_err(|e| eprintln!("Could not create stats log: {e}")).ok()
        });
        let mut log = open_log(self.log_stats);
        let svms_log = |log: &Option<StatsLog>| log.as_ref().map(|l| l.path.replace(".csv", "_svms.csv").into());
        *self.svms.log.lock().unwrap() = svms_log(&log);

        let mut live = PlayerTelemetry {
            midi_path: song.path.clone(),
            duration_us,
            is_playing: true,
            log_path: log.as_ref().map(|l| l.path.clone()),
            ..PlayerTelemetry::default()
        };
        let mut abs_time_us: u64 = 0;
        let mut seg_idx: usize = 0;
        // Notes decoded and not played, since the last second was reported.
        let (mut notes_this_second, mut skipped_this_second) = (0u64, 0u64);

        let mut last_second = Instant::now();
        let mut last_ui = Instant::now();
        let mut pending_seek: Option<u64> = None;

        self.clock.set_running(abs_time_us);
        self.telemetry_tx.send(live.clone()).ok();

        loop {
            if self.stop.load(Ordering::SeqCst) {
                self.all_notes_off();
                self.clock.set_paused(abs_time_us);
                return None;
            }

            // --- Command Handling ---
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                match cmd {
                    PlayerCommand::Seek(pos_us) => {
                        pending_seek = Some(pos_us);
                    }
                    PlayerCommand::Stop => {
                        self.all_notes_off();
                        self.clock.reset();
                        return None;
                    }
                    PlayerCommand::Halt => {
                        // The seek waits for the next Resume, which then starts at the top.
                        self.clock.set_paused(0);
                        abs_time_us = 0;
                        pending_seek = Some(0);
                        self.panic();
                    }
                    PlayerCommand::Pause => {
                        if !self.clock.is_paused() {
                            abs_time_us = self.clock.now_us();
                            self.clock.set_paused(abs_time_us);
                        }
                    }
                    PlayerCommand::Resume => {
                        if self.clock.is_paused() {
                            abs_time_us = self.clock.now_us();
                            self.clock.set_running(abs_time_us);
                            self.clocks = None;
                        }
                    }
                    PlayerCommand::Play(next_song) => {
                        self.all_notes_off();
                        self.clock.set_paused(0);
                        return Some(next_song);
                    }
                    PlayerCommand::SetOutput(choice) => {
                        // Switch synths mid-song; re-chase so held notes keep sounding.
                        self.all_notes_off();
                        self.out = Output::Closed;
                        self.choice = choice;
                        self.out = Output::open(&self.choice, self.omni.as_ref(), &self.svms);
                        self.out.prepare_song(song.midi.pitch_range.map_or(0, |r| r.1));
                        pending_seek = Some(self.clock.now_us());
                    }
                    PlayerCommand::SetSynthLimit(limit) => {
                        self.synth_limit = limit;
                        let _ = to_decoder.send(ToDecoder::SynthLimit(limit));
                    }
                    PlayerCommand::SetSkipping(on) => {
                        self.skipping = on;
                        let _ = to_decoder.send(ToDecoder::Skipping(on));
                    }
                    PlayerCommand::SetCollapse(us) => {
                        self.collapse_us = us;
                        let _ = to_decoder.send(ToDecoder::Collapse(us));
                    }
                    PlayerCommand::SetStatsLog(on) => {
                        self.log_stats = on;
                        log = if on { log.or_else(|| open_log(true)) } else { None };
                        live.log_path = log.as_ref().map(|l| l.path.clone());
                        *self.svms.log.lock().unwrap() = svms_log(&log);
                    }
                    PlayerCommand::SetLongData(on) => self.long_data = on,
                    PlayerCommand::SetSvmsBatch(on) => {
                        self.svms.batch = on;
                        self.out.set_svms_batch(on);
                    }
                    PlayerCommand::SetSvmsDirect(on) => {
                        self.svms.direct = on;
                        self.out.set_svms_direct(on);
                    }
                }
            }

            let (paused, now_us, speed) = self.clock.snapshot();
            if paused {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            let want_timed = self.out.can_timed();
            if want_timed != timed_on {
                timed_on = want_timed;
                feedback.timed.store(timed_on, Ordering::Relaxed);
                feedback.ahead_us.store(AHEAD_US + if timed_on { TIMED_LEAD_US } else { 0 }, Ordering::Relaxed);
            }

            if let Some(target_us) = pending_seek.take() {
                let target_tick = tempo.time_to_tick(target_us.min(duration_us));
                let seek = Cursor::seek(&song, target_tick);
                abs_time_us = tempo.tick_to_time_with_cache(target_tick, &mut seg_idx);
                // Everything decoded so far is from before the seek.
                epoch = epoch.wrapping_add(1);
                let _ = to_decoder.send(ToDecoder::Seek {
                    epoch,
                    cursor: seek.cursor,
                    chase: seek.chase.clone(),
                    started: seek.started,
                    time_us: abs_time_us,
                });
                while let Ok(old) = slices.try_recv() {
                    feedback.take(old.msgs.len());
                    let _ = spare.try_send(old);
                }
                waiting = None;
                exhausted = false;
                self.clock.set_running(abs_time_us);
                live.notes_played = seek.started;
                live.polyphony = seek.chase.len() as u32;
                live.peak_polyphony = live.peak_polyphony.max(live.polyphony);
                notes_this_second = 0;
                live.nps = 0;
                live.playback_time_us = abs_time_us;
                live.is_playing = true;
                self.telemetry_tx.send(live.clone()).ok();

                self.all_notes_off();
                self.send_events(&song, &seek.controllers, &seek.sysex);
                self.out.send_batch(&seek.chase);
                continue;
            }

            let slice = match waiting.take() {
                Some(slice) => slice,
                None => {
                    // The song ran out: it is over once its time has.
                    if exhausted {
                        if now_us >= duration_us {
                            // Finished: pause at the end but stay on this song so seeks still work.
                            self.all_notes_off();
                            abs_time_us = duration_us;
                            self.clock.set_paused(abs_time_us);
                            live.playback_time_us = abs_time_us;
                            live.is_playing = false;
                            live.nps = 0;
                            live.polyphony = 0;
                            live.stats = SchedStats::default();
                            self.telemetry_tx.send(live.clone()).ok();
                        } else {
                            thread::sleep(Duration::from_millis(5));
                        }
                        continue;
                    }
                    match slices.recv_timeout(Duration::from_micros(500)) {
                        Ok(slice) => {
                            feedback.take(slice.msgs.len());
                            slice
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                            self.all_notes_off();
                            return None;
                        }
                    }
                }
            };
            if slice.epoch != epoch {
                let _ = spare.try_send(slice);
                continue;
            }
            if slice.end {
                exhausted = true;
                let _ = spare.try_send(slice);
                continue;
            }

            // Wait for its time. Sleep in short slices (commands stay responsive), then
            // spin the last stretch for accuracy. With timestamps it goes out a few ms
            // early instead (the synth knows when), so nothing needs spinning; a slice
            // with SysEx still goes out on time, since SysEx can't be timestamped.
            let has_times = slice.times.last().map_or(0, |t| t.1 as usize) == slice.msgs.len();
            let timed = timed_on && slice.sysex.is_empty() && has_times;
            let lead = if timed { (TIMED_LEAD_US as f64 * speed) as u64 } else { 0 };
            // Song time runs `speed`x faster than wall time.
            let wait_us = (slice.first_us.saturating_sub(now_us).saturating_sub(lead) as f64 / speed) as u64;
            if wait_us > 1_500 {
                thread::sleep(Duration::from_micros((wait_us - 1_000).min(5_000)));
                waiting = Some(slice);
                continue;
            }
            if wait_us > 0 && !timed {
                std::hint::spin_loop();
                waiting = Some(slice);
                continue;
            }

            // Everything due by now goes out in order; behind the clock, slices follow
            // each other without a pause (no decoding in between: that's another thread).
            live.lag_us = (now_us.saturating_sub(slice.first_us) as f64 / speed) as u64; // wall time
            feedback.lag_us.store(live.lag_us, Ordering::Relaxed);
            abs_time_us = slice.first_us;
            acc.ticks += slice.ticks;
            acc.sched += slice.own;
            notes_this_second += slice.notes;
            skipped_this_second += slice.skipped;
            (live.notes_played, live.polyphony, live.peak_polyphony) =
                (slice.notes_played, slice.polyphony, slice.peak_polyphony);

            // Send, timing the synth separately from the decoding.
            let send_start = Instant::now();
            if timed {
                self.send_timed(&slice, speed);
            } else {
                self.send_events(&song, &slice.msgs, &slice.sysex);
                self.clocks = None; // these go as of now, and the rest of their tick after them
            }
            let done = Instant::now();
            let send_time = done - send_start;
            acc.synth += send_time;
            acc.worst_batch = acc.worst_batch.max(send_time);
            acc.msgs += slice.msgs.len() as u64;

            // What the synth costs, for the skipper's budget (only from slices big
            // enough to measure).
            if slice.msgs.len() >= 32 {
                synth_ns += 0.2 * (send_time.as_nanos() as f32 / slice.msgs.len() as f32 - synth_ns);
                feedback.synth_ns.store(synth_ns.to_bits(), Ordering::Relaxed);
            }
            let _ = spare.try_send(slice);

            // --- Telemetry and Stats ---
            if done - last_second >= Duration::from_secs(1) {
                live.nps = std::mem::take(&mut notes_this_second);
                live.skipped_nps = std::mem::take(&mut skipped_this_second);
                live.stats = acc.take();
                live.stats.batched = self.out.batched();
                live.playback_time_us = self.clock.now_us();
                if let Some(log) = &mut log {
                    log.row(&live, speed, &self.choice, self.skipping);
                }
                last_second = done;
            }

            if done - last_ui >= UI_UPDATE {
                live.svms = self.out.svms_stats();
                live.playback_time_us = self.clock.now_us();
                live.is_playing = !self.clock.is_paused();
                self.telemetry_tx.send(live.clone()).ok();
                last_ui = done;
            }
        }
    }

    /// Send a batch that may hold SysEx markers: the messages between them go out as
    /// batches, each SysEx on its own, in order.
    fn send_events(&mut self, song: &SongData, msgs: &[u32], sysex: &[SysexRef]) {
        if self.long_data && self.out.can_long() {
            // All of it through long messages, even a few events: they don't go through
            // the synth's event buffer, so mixing the paths could reorder them.
            let Self { out, stream_buf, .. } = self;
            return stream_chunks(song, msgs, sysex, stream_buf, |b| out.send_long(b));
        }
        if sysex.is_empty() {
            return self.out.send_batch(msgs);
        }
        let (mut from, mut bytes) = (0, Vec::new());
        for (i, &m) in msgs.iter().enumerate() {
            if m as u8 != 0xF0 {
                continue;
            }
            self.out.send_batch(&msgs[from..i]);
            from = i + 1;
            let x = sysex[(m >> 8) as usize];
            bytes.clear();
            if x.status == 0xF0 {
                bytes.push(0xF0);
            }
            bytes.extend_from_slice(song.midi.sysex(x.at, x.len));
            self.out.send_long(&bytes);
        }
        self.out.send_batch(&msgs[from..]);
    }

    /// Hand a slice to the synth with the time each message is due, in the synth's clock. A
    /// tick that takes several slices keeps to the clocks as they were read for its first, so
    /// that all of it has the same timestamp however long it takes to send.
    fn send_timed(&mut self, slice: &Slice, speed: f64) {
        let clocks = match self.clocks.filter(|_| slice.resumed) {
            Some(clocks) => clocks,
            None => {
                let Some((qpc, freq)) = self.out.synth_clock() else { return };
                Clocks { now_us: self.clock.now_us(), speed, qpc, freq }
            }
        };
        self.clocks = Some(clocks);
        let mut horizon = self.horizon.get();
        stamp_slice(slice.first_us, &slice.times, clocks, &mut horizon, &mut self.stamps);
        self.out.send_batch_at(&slice.msgs, &self.stamps);
        self.horizon.set(horizon);
    }

    /// Wait for what was handed to the synth with a time in the future to play out, so
    /// that what is sent next (silencing, a seek's chase) comes after it.
    fn wait_for_horizon(&self) {
        let horizon = self.horizon.replace(0);
        if let Some((now, freq)) = self.out.synth_clock() {
            if horizon > now {
                thread::sleep(Duration::from_micros((horizon - now) * 1_000_000 / freq.max(1) + 200));
            }
        }
    }

    /// Silence everything now: throw away what the synth has queued, cut its voices (All Sound
    /// Off, which also ends release tails) and release the notes and controllers.
    fn panic(&self) {
        self.wait_for_horizon();
        self.out.reset();
        let sound_off: Vec<u32> = (0..16).map(|ch| pack_short(0xB0 | ch, 120, 0)).collect();
        self.out.send_batch(&sound_off);
        self.all_notes_off();
    }

    fn all_notes_off(&self) {
        self.wait_for_horizon();
        let msgs: Vec<u32> = (0..16)
            .flat_map(|ch| {
                [
                    pack_short(0xB0 | ch, 123, 0), // All notes off
                    pack_short(0xB0 | ch, 121, 0), // Reset all controllers
                ]
            })
            .collect();
        self.out.send_batch(&msgs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Steps the switch every 500 µs, `per_slice` notes a slice, behind the clock or not,
    /// until it says something or `limit_us` passes; how long that took.
    fn mode_until(m: &mut ModeSwitch, parallel: bool, behind: bool, per_slice: u64, clock: &mut (u64, u64), limit_us: u64) -> Option<(bool, u64)> {
        let t0 = mode_epoch();
        let start = clock.0;
        while clock.0 - start < limit_us {
            (clock.0, clock.1) = (clock.0 + 500, clock.1 + per_slice);
            if let Some(go) = m.step(parallel, behind, clock.1, t0 + Duration::from_micros(clock.0)) {
                return Some((go, clock.0 - start));
            }
        }
        None
    }

    fn mode_epoch() -> Instant {
        static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *T0.get_or_init(Instant::now)
    }

    #[test]
    fn the_engine_goes_parallel_only_while_serial_cannot_keep_up() {
        let window = MEASURE_LOAD.as_micros() as u64;
        let mut clock = (0, 0);
        let mut m = ModeSwitch::new(mode_epoch());
        // On time: never.
        assert_eq!(mode_until(&mut m, false, false, 50_000, &mut clock, 2_000_000), None);
        // Behind, now and then on time again: not while no whole period was behind.
        for _ in 0..8 {
            assert_eq!(mode_until(&mut m, false, true, 50_000, &mut clock, window / 2), None);
            assert_eq!(mode_until(&mut m, false, false, 50_000, &mut clock, 500), None);
        }
        // Behind for good: parallel once a whole period behind has measured serial's speed.
        let (go, took) = mode_until(&mut m, false, true, 50_000, &mut clock, 2_000_000).unwrap();
        assert!(go && took <= window * 2 + 500, "parallel after {took} µs");

        // Dense: 80M notes/s at 10 ns each (as serial measured) is more than one thread does
        // in that time, so it stays parallel, though it keeps up.
        assert_eq!(mode_until(&mut m, true, false, 40_000, &mut clock, 1_000_000), None);
        // Slices keep coming every 500 µs, but with 2M notes/s the serial engine would be
        // 2% busy: back to serial within the measuring period, though it never waits long.
        let (go, took) = mode_until(&mut m, true, false, 1_000, &mut clock, 1_000_000).expect("still parallel after a second of light load");
        assert!(!go && took <= window * 2 + 500, "took {took} µs");
    }

    #[test]
    fn the_engine_leaves_a_parallel_mode_slower_than_serial_and_waits_before_trying_again() {
        let window = MEASURE_LOAD.as_micros() as u64;
        let mut clock = (0, 0);
        let mut m = ModeSwitch::new(mode_epoch());
        // Serial does 100M notes/s (50k a slice), behind the clock all along.
        assert_eq!(mode_until(&mut m, false, true, 50_000, &mut clock, 2_000_000).map(|x| x.0), Some(true));
        // Faster (150M notes/s): parallel until it is time to measure serial again.
        let (go, took) = mode_until(&mut m, true, true, 75_000, &mut clock, 10_000_000).unwrap();
        let probe = window * PROBE_SERIAL_AFTER as u64;
        assert!(!go && took >= probe && took <= probe + 20_000, "measured serial again after {took} µs");
        // No hold-off after that: parallel again once serial is measured.
        assert_eq!(mode_until(&mut m, false, true, 50_000, &mut clock, window * 2 + 500).map(|x| x.0), Some(true));
        for hold in [HOLD_OFF_FIRST, HOLD_OFF_FIRST * 2] {
            let hold = hold.as_micros() as u64;
            // Behind all along, yet through 30M notes/s: back to serial soon.
            let (go, took) = mode_until(&mut m, true, true, 15_000, &mut clock, 1_000_000).expect("still parallel after a second of it being slower");
            assert!(!go && took <= window * 2 + 500);
            // Behind again, but parallel was just found slower: not before the hold-off,
            // which doubles each time.
            assert_eq!(mode_until(&mut m, false, true, 50_000, &mut clock, hold - 1_000), None);
            assert_eq!(mode_until(&mut m, false, true, 50_000, &mut clock, window + 1_000).map(|x| x.0), Some(true));
        }
    }

    #[test]
    fn seek_chases_sounding_notes() {
        // Bass note held 0..384 on ch 1; C4 on ch 0 every quarter (96 ticks), 96 long.
        let mut trk = vec![0x00, 0x91, 48, 80];
        for _ in 0..4 {
            trk.extend_from_slice(&[0x00, 0x90, 60, 100, 0x60, 0x80, 60, 0]);
        }
        trk.extend_from_slice(&[0x00, 0x81, 48, 0]);
        let mut f = b"MThd".to_vec();
        f.extend_from_slice(&[0, 0, 0, 6, 0, 0, 0, 1, 0, 96]);
        f.extend_from_slice(b"MTrk");
        f.extend_from_slice(&(trk.len() as u32).to_be_bytes());
        f.extend_from_slice(&trk);
        let path = std::env::temp_dir().join("kimrashi_seek_test.mid");
        std::fs::write(&path, f).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();

        let s = Cursor::seek(&song, 120);
        assert_eq!(s.started, 3);
        assert_eq!(s.chase, [pack_short(0x91, 48, 80), pack_short(0x90, 60, 100)]);
        let mut cursor = s.cursor;
        assert_eq!(cursor.offs.next_below(u64::MAX), Some(192));
        let mut offs: Vec<_> = cursor.offs.keys().collect();
        offs.sort();
        assert_eq!(offs, [(192, 0, 60), (384, 1, 48)]);
    }

    #[test]
    fn seek_chases_controller_state() {
        // ch 0: bank, program, volume twice (last wins), bend; RPN 0 data; then a note at 200.
        let trk = [
            0x00, 0xB0, 0, 5, 0x00, 0xC0, 9, 0x00, 0xB0, 7, 100, 0x01, 0xB0, 7, 50,
            0x00, 0xE0, 1, 2, 0x00, 0xB0, 101, 0, 0x00, 0xB0, 100, 0, 0x00, 0xB0, 6, 12,
            0x81, 0x48, 0x90, 60, 100, 0x10, 0x80, 60, 0,
        ];
        let mut f = b"MThd".to_vec();
        f.extend_from_slice(&[0, 0, 0, 6, 0, 0, 0, 1, 0, 96]);
        f.extend_from_slice(b"MTrk");
        f.extend_from_slice(&(trk.len() as u32).to_be_bytes());
        f.extend_from_slice(&trk);
        let path = std::env::temp_dir().join("kimrashi_seek_ctl_test.mid");
        std::fs::write(&path, f).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let s = Cursor::seek(&song, 100);
        let m = |st, a, b| pack_short(st, a, b);
        // bank, program, then the rest by tick; volume 100 was overwritten by 50.
        assert_eq!(
            s.controllers,
            [m(0xB0, 0, 5), m(0xC0, 9, 0), m(0xB0, 7, 50), m(0xE0, 1, 2), m(0xB0, 101, 0), m(0xB0, 100, 0), m(0xB0, 6, 12)]
        );
        assert!(s.chase.is_empty());
        assert!(Cursor::seek(&song, 0).controllers.is_empty());
    }

    #[test]
    fn sysex_is_played_in_order_and_chased_from_the_last_reset() {
        let trk = [
            0x00, 0xB0, 7, 90, // tick 0: volume (undone by the reset)
            0x0A, 0xF0, 5, 0x7E, 0x7F, 0x09, 0x01, 0xF7, // tick 10: GM on
            0x0A, 0xF0, 3, 0x41, 0x10, 0xF7, // tick 20
            0x00, 0xB0, 10, 64, // tick 20: pan
            0x0A, 0x90, 60, 100, 0x0A, 0x80, 60, 0, // tick 30..40
        ];
        let mut f = b"MThd".to_vec();
        f.extend_from_slice(&[0, 0, 0, 6, 0, 0, 0, 1, 0, 96]);
        f.extend_from_slice(b"MTrk");
        f.extend_from_slice(&(trk.len() as u32).to_be_bytes());
        f.extend_from_slice(&trk);
        let path = std::env::temp_dir().join(format!("kimrashi_sysex_test_{}.mid", std::process::id()));
        std::fs::write(&path, f).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let _ = std::fs::remove_file(&path);

        let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
        let mut batch = vec![];
        while let Some(tick) = eng.next_tick() {
            eng.process_tick(tick, 0, 0.0, &mut batch);
        }
        let m = &song.midi;
        let bytes: Vec<_> = eng.sysex.iter().map(|x| (x.status, m.sysex(x.at, x.len).to_vec())).collect();
        assert_eq!(bytes, [(0xF0, vec![0x7E, 0x7F, 0x09, 0x01, 0xF7]), (0xF0, vec![0x41, 0x10, 0xF7])]);
        assert_eq!(
            batch,
            [pack_short(0xB0, 7, 90), sysex_marker(0), sysex_marker(1), pack_short(0xB0, 10, 64), pack_short(0x90, 60, 100), pack_short(0x80, 60, 0)]
        );

        // As a byte stream: running status, the note-off as a velocity-0 note-on, and each
        // SysEx in a message of its own (the chunk before it ends there).
        let mut chunks: Vec<Vec<u8>> = vec![];
        stream_chunks(&song, &batch, &eng.sysex, &mut vec![], |b| chunks.push(b.to_vec()));
        assert_eq!(
            chunks,
            [
                vec![0xB0, 7, 90],
                vec![0xF0, 0x7E, 0x7F, 0x09, 0x01, 0xF7],
                vec![0xF0, 0x41, 0x10, 0xF7],
                vec![0xB0, 10, 64, 0x90, 60, 100, 60, 0],
            ]
        );

        // Seeking to tick 25: the volume came before the reset, so only the reset, the
        // later SysEx and the pan are sent.
        let s = Cursor::seek(&song, 25);
        assert_eq!(s.controllers, [sysex_marker(0), sysex_marker(1), pack_short(0xB0, 10, 64)]);
        assert_eq!(s.sysex.len(), 2);
        assert_eq!(m.sysex(s.sysex[0].at, s.sysex[0].len), [0x7E, 0x7F, 0x09, 0x01, 0xF7]);
        // At tick 15 only the reset is behind it; at tick 5 only the volume.
        assert_eq!(Cursor::seek(&song, 15).controllers, [sysex_marker(0)]);
        assert_eq!(Cursor::seek(&song, 5).controllers, [pack_short(0xB0, 7, 90)]);
    }

    /// How fast the playback thread(s) get through a song with no synth to wait for: plays
    /// generated black MIDI unpaced on a closed output and prints what telemetry says.
    /// `cargo test --release player_loop_throughput -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn player_loop_throughput() {
        use crate::clock::PlaybackClock;
        // `SONG=<file>` plays that instead of generated notes, from `FROM_S` seconds.
        let song = match std::env::var("SONG") {
            Ok(file) => SongData::load(&file, 127, &Default::default()).unwrap(),
            Err(_) => {
                let path = std::env::temp_dir().join(format!("kimrashi_loop_{}.mid", std::process::id()));
                std::fs::write(&path, crate::benchmark::midi_file(16, 2_000_000)).unwrap();
                let song = SongData::load(&path, 127, &Default::default()).unwrap();
                let _ = std::fs::remove_file(&path);
                song
            }
        };
        let from_us = std::env::var("FROM_S").ok().and_then(|s| s.parse::<f64>().ok()).map_or(0, |s| (s * 1e6) as u64);
        // `NO_RUN_GROUPS` queues every note-off on its own (as before bulk runs shared entries).
        NO_RUN_GROUPS.with(|g| g.set(std::env::var_os("NO_RUN_GROUPS").is_some()));
        if std::env::var_os("ENGINE_ONLY").is_some() {
            let (decoded, _, hash, secs) = bench_engine(&song);
            return println!("engine alone: {decoded} notes in {secs:.2} s: {:.1} M notes/s, hash {hash:016x}", decoded as f64 / secs / 1e6);
        }
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (tel_tx, tel_rx) = latest();
        let stop = Arc::new(AtomicBool::new(false));
        let clock = Arc::new(PlaybackClock::new());
        clock.set_speed(std::env::var("SPEED").ok().and_then(|s| s.parse().ok()).unwrap_or(1e9));
        Player::new(None, OutputChoice::Kdmapi, cmd_rx, tel_tx, stop.clone(), clock);
        let total = song.midi.note_count;
        crate::output::SIM_SYNTH_NS.store(std::env::var("SYNTH_NS").ok().and_then(|s| s.parse().ok()).unwrap_or(0), Ordering::Relaxed);
        cmd_tx.send(PlayerCommand::SetSkipping(std::env::var_os("SKIP").is_some())).unwrap();
        cmd_tx.send(PlayerCommand::Play(song)).unwrap();
        cmd_tx.send(PlayerCommand::Seek(from_us)).unwrap();
        // Unpaced (a huge speed): the song plays as fast as the player can get through it.
        // Counted from the first report after the seek, for at most `SECS` seconds.
        let limit = Duration::from_secs_f64(std::env::var("SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60.0));
        let start = Instant::now();
        let (mut first, mut played, mut worst_lag, mut busy, mut msgs, mut reports) = (None, 0, 0, 0.0, 0.0, 0);
        while start.elapsed() < limit {
            if let Ok(t) = tel_rx.recv_timeout(Duration::from_millis(100)) {
                if t.playback_time_us < from_us {
                    continue;
                }
                first.get_or_insert((Instant::now(), t.notes_played));
                played = t.notes_played;
                worst_lag = worst_lag.max(t.lag_us);
                (busy, msgs, reports) = (busy + t.stats.sched_busy, msgs + t.stats.msgs_per_sec as f64, reports + 1);
                if !t.is_playing && played > 0 {
                    break;
                }
            }
        }
        let (t0, played0) = first.unwrap();
        let secs = t0.elapsed().as_secs_f64();
        stop.store(true, Ordering::SeqCst);
        println!("{} of {total} notes in {secs:.2} s: {:.1} M notes/s, worst lag {worst_lag} us, decoder busy {:.0}%, {:.1} M msg/s sent",
            played - played0, (played - played0) as f64 / secs / 1e6, busy / reports.max(1) as f32 * 1e2, msgs / reports.max(1) as f64 / 1e6);
    }

    #[test]
    fn the_player_sends_what_the_engine_makes_and_plays_it_again_after_a_seek_or_halt() {
        use crate::clock::PlaybackClock;
        let _one = ONE_PLAYER.lock().unwrap_or_else(|e| e.into_inner());
        let (song, _) = load_random_song("pipeline");
        let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
        let mut want = vec![];
        while let Some(tick) = eng.next_tick() {
            eng.process_tick(tick, 0, 0.0, &mut want);
        }
        assert!(want.len() > 500);

        *crate::output::CAPTURE.lock().unwrap() = Some(vec![]);
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (tel_tx, tel_rx) = latest();
        let stop = Arc::new(AtomicBool::new(false));
        let clock = Arc::new(PlaybackClock::new());
        clock.set_speed(1e6); // the song is over in an instant
        Player::new(None, OutputChoice::Kdmapi, cmd_rx, tel_tx, stop.clone(), clock.clone());
        let finished = || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(20) {
                if let Ok(t) = tel_rx.recv_timeout(Duration::from_millis(50)) {
                    if !t.is_playing && t.playback_time_us > 0 {
                        return;
                    }
                }
            }
            panic!("the song did not finish");
        };
        let take = || std::mem::take(crate::output::CAPTURE.lock().unwrap().as_mut().unwrap());
        // Everything a pass sends, minus the all-notes-off (2 messages x 16 channels) at its end.
        let check = |got: Vec<u32>, lead: usize| {
            assert_eq!(got.len(), lead + want.len() + 32);
            assert!(got[lead..got.len() - 32] == want[..], "the messages differ");
        };
        cmd_tx.send(PlayerCommand::SetSkipping(false)).unwrap();
        cmd_tx.send(PlayerCommand::Play(song)).unwrap();
        finished();
        check(take(), 0);

        // Like the UI's seek: the clock runs from there, and the player is told.
        clock.set_running(0);
        cmd_tx.send(PlayerCommand::Seek(0)).unwrap();
        finished();
        check(take(), 32); // the seek's own all-notes-off first

        // Halt: All Sound Off, then the usual all-notes-off, and the clock parked at the start.
        cmd_tx.send(PlayerCommand::Halt).unwrap();
        let mut silence: Vec<u32> = (0..16).map(|ch| pack_short(0xB0 | ch, 120, 0)).collect();
        silence.extend((0..16).flat_map(|ch| [pack_short(0xB0 | ch, 123, 0), pack_short(0xB0 | ch, 121, 0)]));
        let (start, mut got) = (Instant::now(), vec![]);
        while got.len() < silence.len() && start.elapsed() < Duration::from_secs(5) {
            got.extend(take());
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(50)); // anything more would show here
        got.extend(take());
        assert!(got == silence, "halt sent {got:?}");
        let (paused, now_us, _) = clock.snapshot();
        assert!(paused && now_us == 0, "the clock is not parked at the start");
        // Playing again starts the whole song over.
        cmd_tx.send(PlayerCommand::Resume).unwrap();
        clock.set_running(0);
        finished();
        check(take(), 32);
        wind_down(&stop, cmd_tx, tel_rx);
        *crate::output::CAPTURE.lock().unwrap() = None;
    }

    /// Tests that play on the closed output with a capture on, one at a time: it is shared.
    static ONE_PLAYER: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Stop a player and wait until its thread is gone: it sends all-notes-off as it ends, which
    /// the next test's capture would get.
    fn wind_down(stop: &AtomicBool, cmd_tx: Sender<PlayerCommand>, tel_rx: Receiver<PlayerTelemetry>) {
        stop.store(true, Ordering::SeqCst);
        drop(cmd_tx);
        let start = Instant::now();
        while !matches!(tel_rx.recv_timeout(Duration::from_millis(50)), Err(crossbeam_channel::RecvTimeoutError::Disconnected)) {
            assert!(start.elapsed() < Duration::from_secs(20), "the player did not stop");
        }
    }

    #[test]
    fn a_tick_sent_in_parts_keeps_its_messages_their_order_and_one_timestamp() {
        use crate::clock::PlaybackClock;
        let _one = ONE_PLAYER.lock().unwrap_or_else(|e| e.into_inner());
        let song = chord_song();
        // What each tick sends; a zero-length note's note-off is a turn of its own.
        let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
        let (mut want, mut ticks) = (vec![], vec![]);
        while let Some(tick) = eng.next_tick() {
            let from = want.len();
            eng.process_tick(tick, 0, 0.0, &mut want);
            let shorts: Vec<u32> = want.drain(from..).filter(|&m| m as u8 != 0xF0).collect();
            let sysex = !std::mem::take(&mut eng.sysex).is_empty();
            want.extend(shorts);
            ticks.push((tick, want.len() - from, sysex));
        }
        assert!(ticks.iter().filter(|t| t.1 > 2 * MAX_PART_MSGS).count() >= 3, "{ticks:?}");

        *crate::output::CAPTURE_TIMED.lock().unwrap() = Some(vec![]);
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let (tel_tx, tel_rx) = latest();
        let stop = Arc::new(AtomicBool::new(false));
        Player::new(None, OutputChoice::Kdmapi, cmd_rx, tel_tx, stop.clone(), Arc::new(PlaybackClock::new()));
        cmd_tx.send(PlayerCommand::SetSkipping(false)).unwrap();
        cmd_tx.send(PlayerCommand::Play(song)).unwrap();
        let start = Instant::now();
        while !matches!(tel_rx.recv_timeout(Duration::from_millis(50)), Ok(t) if !t.is_playing && t.playback_time_us > 0) {
            assert!(start.elapsed() < Duration::from_secs(20), "the song did not finish");
        }
        let got = crate::output::CAPTURE_TIMED.lock().unwrap().take().unwrap();
        wind_down(&stop, cmd_tx, tel_rx);

        // All of it, then the all-notes-off (2 messages x 16 channels).
        assert_eq!(got.len(), want.len() + 32);
        assert!(got.iter().zip(&want).all(|(g, w)| g.0 == *w), "the messages differ");
        assert!(got.windows(2).all(|w| w[0].1 <= w[1].1), "a timestamp goes back");
        let mut at = 0;
        for &(tick, n, sysex) in &ticks {
            // (A part with a SysEx goes without a timestamp, and the rest of its tick after it.)
            let same = got[at..at + n].windows(2).all(|w| w[0].1 == w[1].1);
            assert!(same || sysex, "tick {tick} has more than one timestamp");
            at += n;
        }
    }

    /// Read a byte stream back into messages the way a synth would (running status, SysEx
    /// as markers' worth of bytes), with note-offs as the note-ons of velocity 0 they were sent as.
    fn read_stream(bytes: &[u8]) -> Vec<u32> {
        let (mut out, mut i, mut running) = (vec![], 0, 0u8);
        while i < bytes.len() {
            if bytes[i] & 0x80 != 0 {
                running = bytes[i];
                i += 1;
            }
            assert!(running != 0, "data without a status");
            let n = if matches!(running & 0xF0, 0xC0 | 0xD0) { 1 } else { 2 };
            let d = &bytes[i..i + n];
            assert!(d.iter().all(|&b| b < 0x80), "a status byte inside a message");
            out.push(pack_short(running, d[0], *d.get(1).unwrap_or(&0)));
            i += n;
        }
        out
    }

    #[test]
    fn byte_streams_read_back_as_the_messages_they_were_made_from() {
        let (song, _) = load_random_song("stream");
        let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
        let (mut batch, mut sent) = (vec![], 0);
        while let Some(tick) = eng.next_tick() {
            eng.process_tick(tick, 0, 0.0, &mut batch);
        }
        let batch = batch.repeat(20); // enough for several chunks
        let mut chunks = vec![];
        stream_chunks(&song, &batch, &[], &mut vec![], |b| {
            assert!(b.len() < 4096 + 3);
            chunks.push(b.to_vec());
        });
        assert!(chunks.len() > 1);
        let got: Vec<u32> = chunks.iter().flat_map(|c| read_stream(c)).collect();
        let want: Vec<u32> = batch
            .iter()
            .map(|&m| if m & 0xF0 == 0x80 { pack_short(m as u8 | 0x10, (m >> 8) as u8, 0) } else { m })
            .collect();
        assert_eq!(got, want);
        // and it is shorter than the 4 bytes a message
        sent += chunks.iter().map(|c| c.len()).sum::<usize>();
        assert!(sent < batch.len() * 3, "{sent} bytes for {} messages", batch.len());
    }

    #[test]
    fn timestamps_follow_the_song_clock_and_never_go_backwards() {
        let (mut last, mut out) = (0, vec![]);
        // A 10 MHz clock at 2x speed: a song microsecond is 5 ticks. Due 2000, 2500 and
        // 2500 song us ahead of now.
        let clocks = |now_us, qpc| Clocks { now_us, speed: 2.0, qpc, freq: 10_000_000 };
        stamp_slice(1_000_000, &[(1_000, 4), (1_500, 5), (1_500, 9)], clocks(999_000, 5_000), &mut last, &mut out);
        assert_eq!(out, [(15_000, 4), (17_500, 5), (17_500, 9)]);
        // A later slice that is already late goes as of now, but not before what was sent.
        stamp_slice(1_000_200, &[(0, 1)], clocks(1_001_000, 5_100), &mut last, &mut out);
        assert_eq!((&out[..], last), (&[(17_500, 1)][..], 17_500));
        // On time and past the horizon: its own time.
        stamp_slice(1_010_000, &[(0, 1)], clocks(1_001_000, 5_100), &mut last, &mut out);
        assert_eq!(out, [(5_100 + 45_000, 1)]);
    }

    #[test]
    fn skipper_merges_restrikes_without_stuck_or_cut_notes() {
        let mut s = Skipper::new(0, true);
        let slot = Skipper::slot(0, 60);
        s.interval_us = 1_000; // under pressure

        assert!(s.note_on(slot, 0, Some(10), 100)); // sent
        assert!(!s.note_on(slot, 500, Some(40), 3_000)); // re-strike while sounding: merged
        assert!(!s.note_on(slot, 900, Some(30), 2_000)); // merged too; hold stays at 40
        // The sent note's off at tick 10 is postponed to cover the merged notes...
        assert_eq!(s.note_off(slot, 10), OffAction::Postpone(40));
        // ...then sent at 40: exactly one off per sent on, nothing stuck.
        assert_eq!(s.note_off(slot, 40), OffAction::Send);
        assert_eq!(s.keys[slot].sounding, 0);

        // Silent key, struck too soon: short blips are skipped, long notes still play.
        assert!(!s.note_on(slot, 950, Some(50), 100));
        assert!(s.note_on(slot, 960, Some(900), 50_000));
        // Outside the interval: always sent.
        assert!(s.note_on(slot, 5_000, Some(950), 100));
        assert_eq!(s.skipped, 3);

        // No pressure: everything is sent, overlapping voices included.
        s.interval_us = 0;
        assert!(s.note_on(slot, 5_001, Some(960), 100));
        // A merged never-ending note keeps its key held forever (like the original).
        let mut s = Skipper::new(0, true);
        s.interval_us = 1_000;
        assert!(s.note_on(slot, 0, Some(10), 100));
        assert!(!s.note_on(slot, 10, None, 0));
        assert_eq!(s.note_off(slot, 10), OffAction::Hold);
    }

    #[test]
    fn collapse_keeps_one_voice_per_key() {
        let costs = Costs::default();
        let later = Instant::now() + std::time::Duration::from_secs(1);
        // A floor under the interval, with or without skipping, and none without collapse.
        for enabled in [false, true] {
            let mut s = Skipper::new(0, enabled);
            s.regulate(0, later, costs);
            assert_eq!(s.interval_us, 0);
            s.collapse_us = 16_000;
            s.regulate(0, later + std::time::Duration::from_secs(1), costs);
            assert_eq!(s.interval_us, 16_000);
        }
        let mut s = Skipper::new(0, false);
        s.collapse_us = 16_000;
        s.regulate(0, later, costs);
        let gap = 16_000;
        let slot = Skipper::slot(3, 60);
        assert!(s.note_on(slot, 0, Some(100), gap * 2)); // the voice
        assert!(!s.note_on(slot, gap / 2, Some(300), gap * 2)); // re-strike within the gap: merged
        assert!(s.note_on(Skipper::slot(4, 60), 1, Some(10), 0)); // other channel: own voice
        assert!(s.note_on(slot, gap, Some(400), gap * 2)); // a gap later: struck again
        // Two voices; the merged note (to 300) is covered by the later one (to 400).
        assert_eq!(s.note_off(slot, 100), OffAction::Send);
        assert_eq!(s.note_off(slot, 400), OffAction::Send);
        assert_eq!(s.keys[slot].sounding, 0);
    }
    /// A file of its own for each call: the tests run at the same time.
    pub(super) fn temp_mid(name: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        std::env::temp_dir().join(format!("kimrashi_{name}_{}_{}.mid", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
    }

    /// What a tick should send: its note-offs (sorted), then its messages in track order.
    type Tick = (Vec<u32>, Vec<u32>);

    /// Write a song of three tracks of notes on different keys (and some controllers) to
    /// `path`, and return what each tick should send.
    fn random_song(path: &std::path::Path) -> std::collections::BTreeMap<u64, Tick> {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut want: std::collections::BTreeMap<u64, Tick> = Default::default();
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, 3, 0, 96]);
        for _ in 0..3 {
            // (tick, 0 = note-off, which goes first in a tick, and the message)
            let mut events: Vec<(u64, u8, u32)> = vec![];
            let mut busy_until = [0u64; SLOTS];
            let mut tick = 0u64;
            for _ in 0..300 {
                tick += rnd(6);
                let (ch, key) = (rnd(3) as u8, 60 + rnd(12) as u8);
                if rnd(5) == 0 {
                    let (d1, d2) = (rnd(128) as u8, rnd(128) as u8);
                    events.push((tick, 1, pack_short(0xB0 | ch, d1, d2)));
                } else if busy_until[Skipper::slot(ch, key)] <= tick {
                    let (vel, len) = (1 + rnd(127) as u8, 1 + rnd(20));
                    busy_until[Skipper::slot(ch, key)] = tick + len;
                    events.push((tick, 1, pack_short(0x90 | ch, key, vel)));
                    events.push((tick + len, 0, pack_short(0x80 | ch, key, 0)));
                }
            }
            events.sort_by_key(|e| (e.0, e.1)); // stable: generation order within a kind
            let (mut trk, mut last) = (vec![], 0);
            for &(t, kind, msg) in &events {
                // delta as a variable-length quantity
                let mut delta = vec![((t - last) & 0x7F) as u8];
                let mut d = (t - last) >> 7;
                while d > 0 {
                    delta.push((d & 0x7F) as u8 | 0x80);
                    d >>= 7;
                }
                trk.extend(delta.iter().rev());
                let data = [msg as u8, (msg >> 8) as u8, (msg >> 16) as u8];
                trk.extend_from_slice(if msg as u8 & 0xF0 == 0xC0 { &data[..2] } else { &data[..] });
                last = t;
                let e = want.entry(t).or_default();
                if kind == 0 {
                    e.0.push(msg)
                } else {
                    e.1.push(msg)
                }
            }
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(trk.len() as u32).to_be_bytes());
            file.extend_from_slice(&trk);
        }
        std::fs::write(path, file).unwrap();
        for (offs, _) in want.values_mut() {
            offs.sort();
        }
        want
    }

    fn load_random_song(name: &str) -> (Arc<SongData>, std::collections::BTreeMap<u64, Tick>) {
        let path = temp_mid(name);
        let want = random_song(&path);
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let _ = std::fs::remove_file(&path);
        (song, want)
    }

    #[test]
    fn engine_sends_what_the_file_says_when_nothing_is_skipped() {
        let (song, want) = load_random_song("engine");
        let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
        let mut got: std::collections::BTreeMap<u64, Tick> = Default::default();
        while let Some(tick) = eng.next_tick() {
            let mut batch = vec![];
            eng.process_tick(tick, 0, 0.0, &mut batch);
            let n_offs = batch.iter().take_while(|&&m| m & 0xF0 == 0x80).count();
            let (offs, rest) = batch.split_at(n_offs);
            let e = got.entry(tick).or_default();
            e.0.extend(offs);
            e.0.sort();
            e.1.extend_from_slice(rest);
        }
        assert_eq!(got, want);
        assert_eq!(eng.polyphony, 0);
    }

    #[test]
    fn engine_skipping_leaves_no_stuck_notes() {
        let (song, want) = load_random_song("engine_skip");
        let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
        eng.skipper.interval_us = 600; // 100 us per tick: a key can sound every 6th tick
        let (mut ons, mut offs) = ([0i32; SLOTS], [0i32; SLOTS]);
        let mut sent = 0;
        while let Some(tick) = eng.next_tick() {
            let mut batch = vec![];
            eng.process_tick(tick, tick as u64 * 100, 100.0, &mut batch);
            for m in batch {
                let slot = Skipper::slot(m as u8, (m >> 8) as u8);
                match m & 0xF0 {
                    0x90 => {
                        ons[slot] += 1;
                        sent += 1;
                    }
                    0x80 => offs[slot] += 1,
                    _ => {}
                }
            }
        }
        assert_eq!(ons, offs);
        let asked = want.values().flat_map(|t| &t.1).filter(|&&m| m & 0xF0 == 0x90).count();
        assert!(sent > 0 && sent < asked, "{sent} of {asked}");
        assert_eq!(eng.polyphony, 0);
    }

    /// A song to compare engines on: `tracks` tracks of notes on few keys (so keys are
    /// struck again while sounding), some of them zero-length, with controllers and SysEx
    /// among them.
    pub(super) fn dense_song(name: &str, tracks: usize) -> Arc<SongData> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, tracks as u8, 0, 96]);
        for _ in 0..tracks {
            let mut events: Vec<(u32, Vec<u8>)> = vec![];
            let mut tick = 0u32;
            for _ in 0..600 {
                tick += rnd(4) as u32;
                let (ch, key) = (rnd(3) as u8, 60 + rnd(6) as u8);
                match rnd(12) {
                    0 => events.push((tick, vec![0xB0 | ch, rnd(128) as u8, rnd(128) as u8])),
                    1 => events.push((tick, vec![0xC0 | ch, rnd(128) as u8])),
                    2 => events.push((tick, vec![0xF0, 3, 0x41, rnd(128) as u8, 0xF7])),
                    _ => {
                        let len = [0, 0, 1, 2, 5, 9, 20, 40][rnd(8) as usize];
                        events.push((tick, vec![0x90 | ch, key, 1 + rnd(127) as u8]));
                        events.push((tick + len, vec![0x80 | ch, key, 0]));
                    }
                }
            }
            events.sort_by_key(|e| e.0); // stable: a note-on stays before its own off
            let (mut trk, mut last) = (vec![], 0);
            for (t, data) in &events {
                let mut delta = vec![((t - last) & 0x7F) as u8];
                let mut d = (t - last) >> 7;
                while d > 0 {
                    delta.push((d & 0x7F) as u8 | 0x80);
                    d >>= 7;
                }
                trk.extend(delta.iter().rev());
                trk.extend_from_slice(data);
                last = *t;
            }
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(trk.len() as u32).to_be_bytes());
            file.extend_from_slice(&trk);
        }
        let path = temp_mid(name);
        std::fs::write(&path, file).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let _ = std::fs::remove_file(&path);
        song
    }

    /// 40 tracks that strike 5000 notes each at one tick (every other note with a velocity of
    /// its own, so they are read one by one), let go of them at a later one, and do it again
    /// with a SysEx and zero-length notes among them. A few notes around that.
    pub(super) fn chord_song() -> Arc<SongData> {
        const TRACKS: usize = 40;
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, TRACKS as u8, 0, 96]);
        for t in 0..TRACKS {
            let ch = (t % 16) as u8;
            let mut trk = vec![0, 0x90 | ch, 30, 90, 5, 0x80 | ch, 30, 0]; // ticks 0..5
            for chord in 0..2 {
                trk.extend([5, 0xB0 | ch, 7, 100]);
                for i in 0..5000u32 {
                    trk.extend([0, 0x90 | ch, 40 + (i % 50) as u8, 1 + (i % 2 * (i / 2 % 100)) as u8]);
                    if chord == 1 && i == 2500 {
                        trk.extend([0, 0x80 | ch, 40 + (i % 50) as u8, 0]);
                        if t == 20 {
                            trk.extend([0, 0xF0, 3, 0x41, 0x10, 0xF7]);
                        }
                    }
                }
                for i in (0..5000u32).filter(|&i| chord == 0 || i != 2500) {
                    trk.extend([if i == 0 { 10 } else { 0 }, 0x80 | ch, 40 + (i % 50) as u8, 0]);
                }
            }
            trk.extend([5, 0x90 | ch, 35, 90, 5, 0x80 | ch, 35, 0, 0, 0xFF, 0x2F, 0]);
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(trk.len() as u32).to_be_bytes());
            file.extend_from_slice(&trk);
        }
        let path = temp_mid("chord");
        std::fs::write(&path, file).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let _ = std::fs::remove_file(&path);
        song
    }

    #[test]
    fn a_tick_played_in_parts_is_the_tick_played_whole() {
        for (name, song) in [("chords", chord_song()), ("runs", runs_song()), ("dense", dense_song("parts", 5))] {
            for interval in [0, 800] {
                let play = |piped: bool, most: usize| {
                    let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
                    eng.skipper.interval_us = interval;
                    if piped {
                        eng.read_ahead();
                    }
                    let (mut msgs, mut ticks, mut part) = (vec![], vec![], vec![]);
                    while let Some(tick) = eng.next_tick() {
                        part.clear();
                        let whole = eng.process_part(tick, tick as u64 * 100, 100.0, &mut part, most);
                        assert!(whole || part.len() >= most);
                        assert!(part.len() < most.saturating_add(PART_OVER), "{} messages in a part", part.len());
                        msgs.extend_from_slice(&part);
                        if whole {
                            ticks.push((tick, msgs.len(), eng.off_count));
                        }
                    }
                    (msgs, eng.sysex, ticks, eng.skipper.skipped, eng.notes_played, eng.peak_polyphony, eng.polyphony)
                };
                let want = play(false, usize::MAX);
                assert!(want.0.len() > 1000 && want.6 == 0, "{name}");
                let sizes: &[usize] = if name == "chords" { &[1000, 65536] } else { &[1, 7, 100] };
                for &most in sizes {
                    for piped in [false, true] {
                        assert!(play(piped, most) == want, "{name}, interval {interval}, parts of {most}, piped {piped}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_slice_is_its_ticks_played_one_by_one() {
        for (name, song) in [("chords", chord_song()), ("runs", runs_song()), ("dense", dense_song("slice", 5))] {
            for (interval, ahead) in [(0, false), (0, true), (800, false), (800, true)] {
                let new_eng = || {
                    let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
                    eng.skipper.interval_us = interval;
                    if ahead {
                        eng.read_ahead();
                    }
                    eng
                };
                let time = |tick: u64| (tick * 100, 100.0f32);
                // The messages, when each tick was finished and with which message, and the counters.
                let result = |eng: Engine, msgs: Vec<u32>, ticks: Vec<(u64, usize)>| {
                    (msgs, ticks, eng.sysex, eng.skipper.skipped, eng.notes_played, eng.peak_polyphony, eng.polyphony)
                };
                let (mut eng, mut msgs, mut ticks) = (new_eng(), vec![], vec![]);
                while let Some(tick) = eng.next_tick() {
                    eng.process_tick(tick, time(tick).0, 100.0, &mut msgs);
                    ticks.push((time(tick).0, msgs.len()));
                }
                let one = result(eng, msgs, ticks);
                for (span, most, part) in [(500, 8_192, usize::MAX), (500, 8_192, 1_000), (u64::MAX, 64, 7)] {
                    let (mut eng, mut msgs, mut ticks, mut slices) = (new_eng(), vec![], vec![], 0);
                    while let Some(first) = eng.next_tick() {
                        let us = time(first).0.saturating_add(span);
                        let (resumed, mut slice, mut visits) = (eng.part.is_some(), vec![], vec![]);
                        eng.play(Until { us, msgs: most, part }, time, &mut slice, |us, end, whole| visits.push((us, end, whole)));
                        slices += 1;
                        assert!(visits.iter().skip(1).all(|v| v.0 < us), "{name}: past the slice's end");
                        assert!(!resumed || visits.len() == 1, "{name}: a tick carried on is the last");
                        assert!(visits.iter().rev().skip(1).all(|v| v.2 && v.1 < most), "{name}: went on after its last tick");
                        assert_eq!(visits.last().unwrap().2, eng.part.is_none());
                        ticks.extend(visits.iter().filter(|v| v.2).map(|v| (v.0, msgs.len() + v.1)));
                        msgs.append(&mut slice);
                    }
                    // (The chords are nine ticks, each more than a slice.)
                    if part == usize::MAX && name != "chords" {
                        assert!(slices * 3 < ticks.len() * 2, "{name}: {slices} slices for {} ticks", ticks.len());
                    }
                    assert!(result(eng, msgs, ticks) == one, "{name}, interval {interval}, ahead {ahead}, {span} us, {most}, {part}");
                }
            }
        }
    }

    #[test]
    fn a_seek_in_the_middle_of_a_tick_starts_over_cleanly() {
        let song = chord_song();
        let new_eng = || Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, false));
        let (mut eng, mut want) = (new_eng(), vec![]);
        while let Some(tick) = eng.next_tick() {
            eng.process_tick(tick, 0, 0.0, &mut want);
        }
        let clock = Arc::new(PlaybackClock::new());
        clock.set_paused(1_000_000_000); // everything is due
        let feedback = Arc::new(Feedback {
            lag_us: Default::default(),
            synth_ns: Default::default(),
            ahead_us: Default::default(),
            timed: Default::default(),
            queued: Default::default(),
            decoder: Default::default(),
            parked: Default::default(),
        });
        // A slice is only handed over when it is asked for, and commands are taken meanwhile.
        let (out, slices) = crossbeam_channel::bounded(0);
        let (cmd_tx, cmds) = crossbeam_channel::unbounded();
        let spare = crossbeam_channel::bounded(1).1;
        let d = Decoder {
            song: song.clone(), eng: new_eng(), cmds, out, spare, clock, feedback: feedback.clone(), epoch: 0, costs: Costs::default(),
            seg_idx: 0, ended: false, threads: 0, mode: ModeSwitch::new(Instant::now()), reader: true, ends: vec![],
            since: Default::default(), render_ns: 0.0, render_calm: 0, synth_seq: 0, learn_render: false,
        };
        let decoder = thread::spawn(move || d.run());
        let next = || {
            let s: Slice = slices.recv_timeout(Duration::from_secs(20)).unwrap();
            // (Once it is counted as queued.)
            while feedback.queued.load(Ordering::SeqCst) < s.msgs.len() as u64 {
                thread::yield_now();
            }
            feedback.take(s.msgs.len());
            s
        };
        // The second part of the first dense tick; there are more.
        while !next().resumed {}
        let seek = Cursor::seek(&song, 0);
        cmd_tx.send(ToDecoder::Seek { epoch: 1, cursor: seek.cursor, chase: seek.chase, started: 0, time_us: 0 }).unwrap();
        thread::sleep(Duration::from_millis(50));
        let (mut got, mut fresh) = (vec![], false);
        loop {
            let s = next();
            if s.epoch != 1 {
                continue;
            }
            assert!(fresh || !s.resumed, "the new position starts in the old tick");
            fresh = true;
            if s.end {
                break;
            }
            // SysEx markers count from each slice's first, and there is only one SysEx.
            got.extend(s.msgs);
        }
        assert!(got == want, "{} messages instead of {}", got.len(), want.len());
        drop(cmd_tx);
        decoder.join().unwrap();
    }

    /// Read the tracks here from now on; where each one's reader stands.
    fn read_here(eng: &mut Engine) -> Vec<TrackReader> {
        let song = eng.song.clone();
        let readers = std::mem::replace(&mut eng.pages, Pages::here(&song, vec![])).finish(&song);
        eng.pages = Pages::here(&song, readers.clone());
        readers
    }

    /// Where the tracks stand with everything before the engine's next entry read.
    fn where_it_stands(eng: &mut Engine) -> String {
        let next = eng.pages.next_tick(&eng.song).unwrap_or(u64::MAX);
        format!("{:?}", Cursor::seek(&eng.song, next).cursor.readers)
    }

    /// The reader hands a dense tick over in several pages, and is stopped with some of them
    /// handed over and the rest unread: the tracks must come back where the engine stands.
    #[test]
    fn leaving_the_reader_inside_a_dense_tick_hands_back_the_start_of_it() {
        let song = chord_song();
        let new_eng = || Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
        // Leave before the `leave`th tick, then play the rest; 0 = never entered.
        let play = |leave: usize, wait: bool| {
            let mut eng = new_eng();
            if leave > 0 {
                eng.read_ahead();
            }
            let (mut msgs, mut n) = (vec![], 0);
            while let Some(tick) = eng.next_tick() {
                n += 1;
                if n == leave {
                    if wait {
                        thread::sleep(Duration::from_millis(30)); // the reader fills its pages
                    }
                    let want = where_it_stands(&mut eng);
                    assert!(format!("{:?}", read_here(&mut eng)) == want, "left at {leave}: the tracks are elsewhere");
                }
                eng.process_tick(tick, 0, 0.0, &mut msgs);
            }
            (msgs, n)
        };
        let (want, ticks) = play(0, false);
        for leave in 1..=ticks {
            for wait in [false, true] {
                assert!(play(leave, wait).0 == want, "left at {leave}: the messages differ");
            }
        }
        // And wherever it has got to in the first of the dense ticks, with the engine right before
        // it (any earlier, and the pages of the ticks between say where the tracks were).
        for step in 0..400 {
            let mut eng = new_eng();
            eng.read_ahead();
            for _ in 0..2 {
                let tick = eng.next_tick().unwrap();
                eng.process_tick(tick, 0, 0.0, &mut vec![]);
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_micros(5 * step) {
                std::hint::spin_loop();
            }
            let want = where_it_stands(&mut eng);
            assert!(format!("{:?}", read_here(&mut eng)) == want, "left after {} us: the tracks are elsewhere", 5 * step);
        }
    }

    #[test]
    fn seeking_again_and_again_leaves_no_readers_behind() {
        let song = chord_song();
        let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
        let alone = Arc::strong_count(&song);
        for i in 0..300 {
            eng.restart(Cursor::seek(&song, i % 30).cursor);
            eng.read_ahead();
            // Now and then with a tick begun, dense ones among them.
            if i % 3 == 0 {
                if let Some(tick) = eng.next_tick() {
                    eng.process_part(tick, 0, 0.0, &mut vec![], 1000);
                }
            }
        }
        eng.restart(Cursor::seek(&song, 0).cursor);
        let start = Instant::now();
        while Arc::strong_count(&song) > alone {
            assert!(start.elapsed() < Duration::from_millis(500), "reader threads still hold the song");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn rendering_gets_every_tick_at_its_time() {
        let (song, want) = load_random_song("walk");
        let mut got = vec![];
        let left_out = walk_song(&song, 0, u64::MAX, |us, msgs| {
            if !msgs.is_empty() {
                let offs = msgs.iter().take_while(|&&m| m & 0xF0 == 0x80).count();
                let (mut first, rest) = (msgs[..offs].to_vec(), msgs[offs..].to_vec());
                first.sort();
                got.push((us, (first, rest)));
            }
        });
        let want: Vec<_> = want.into_iter().map(|(tick, msgs)| (song.tempo.tick_to_time_with_cache(tick, &mut 0), msgs)).collect();
        assert!(got == want && left_out == 0);
    }

    /// Three tracks of same-tick runs (bulk reads), now and then broken by a note of its own.
    pub(super) fn runs_song() -> Arc<SongData> {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, 3, 0, 96]);
        for _ in 0..3 {
            let mut events: Vec<(u32, Vec<u8>)> = vec![];
            let mut tick = 0u32;
            for _ in 0..300 {
                tick += 1 + rnd(3) as u32;
                let (ch, vel, len) = (rnd(2) as u8, 1 + rnd(127) as u8, [1, 2, 3, 7, 30][rnd(5) as usize]);
                let lo = rnd(40) as u8;
                for k in 0..rnd(40) as u8 {
                    // Now and then a note of its own velocity or length breaks the run.
                    let (vel, len) = if rnd(15) == 0 { (1 + rnd(127) as u8, rnd(9) as u32) } else { (vel, len) };
                    events.push((tick, vec![0x90 | ch, 30 + lo + k, vel]));
                    events.push((tick + len, vec![0x80 | ch, 30 + lo + k, 0]));
                }
            }
            events.sort_by_key(|e| e.0);
            let (mut trk, mut last) = (vec![], 0);
            for (t, data) in &events {
                let mut delta = vec![((t - last) & 0x7F) as u8];
                let mut d = (t - last) >> 7;
                while d > 0 {
                    delta.push((d & 0x7F) as u8 | 0x80);
                    d >>= 7;
                }
                trk.extend(delta.iter().rev());
                trk.extend_from_slice(data);
                last = *t;
            }
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(trk.len() as u32).to_be_bytes());
            file.extend_from_slice(&trk);
        }
        let path = temp_mid("runs");
        std::fs::write(&path, file).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let _ = std::fs::remove_file(&path);
        song
    }

    /// Note-offs of a bulk run share one queue entry; the messages, in order, are those of
    /// one entry per note, with notes skipped, merged into sounding ones and postponed.
    #[test]
    fn run_note_offs_share_a_queue_entry_and_play_as_before() {
        let song = runs_song();
        let play = |group: bool, interval: u64| {
            NO_RUN_GROUPS.with(|g| g.set(!group));
            let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
            eng.skipper.interval_us = interval;
            let (mut msgs, mut most) = (vec![], 0);
            while let Some(tick) = eng.next_tick() {
                eng.process_tick(tick, tick as u64 * 100, 100.0, &mut msgs);
                most = most.max(eng.offs.len());
            }
            NO_RUN_GROUPS.with(|g| g.set(false));
            assert_eq!(eng.polyphony, 0);
            (msgs, eng.skipper.skipped, most)
        };
        for interval in [0, 250, 800] {
            let (one, skipped, most_one) = play(false, interval);
            let (grouped, skipped_grouped, most_grouped) = play(true, interval);
            assert!(one == grouped, "messages differ at interval {interval}");
            assert_eq!(skipped, skipped_grouped);
            assert!(interval == 0 || skipped > 0);
            assert!(most_grouped * if interval == 0 { 3 } else { 1 } < most_one * 2, "queue {most_grouped} vs {most_one} entries at interval {interval}");
        }
    }

    #[test]
    fn leaving_the_reader_before_taking_anything_hands_back_the_start() {
        // The reader is stopped wherever it is, often mid-tick: whatever it read, nothing
        // was taken, so every track must come back where it started. One note a track, at
        // ticks of their own.
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0x4E, 0x20, 0, 96]); // 20000 tracks
        for i in 0..20_000u32 {
            let d = [(i >> 14) as u8 | 0x80, (i >> 7) as u8 | 0x80, i as u8 & 0x7F];
            let mut trk = d.to_vec();
            trk.extend_from_slice(&[0x90, 60, 100, 1, 0x80, 60, 0, 0, 0xFF, 0x2F, 0]);
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(trk.len() as u32).to_be_bytes());
            file.extend_from_slice(&trk);
        }
        let path = std::env::temp_dir().join(format!("kimrashi_sparse_{}.mid", std::process::id()));
        std::fs::write(&path, file).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let _ = std::fs::remove_file(&path);
        let want = format!("{:?}", Cursor::seek(&song, 0).cursor.readers);
        for _ in 0..20 {
            let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
            eng.read_ahead();
            assert!(format!("{:?}", read_here(&mut eng)) == want);
        }
    }

    #[test]
    fn the_engine_reading_on_a_thread_of_its_own_sends_exactly_the_same() {
        let (random, _) = load_random_song("pipe");
        for (name, song) in [("runs", runs_song()), ("random", random), ("chords", chord_song()), ("dense", dense_song("ahead", 5))] {
            for interval in [0, 250, 800] {
                // Piped from the start, and also leaving the reader and taking it back every
                // `toggle` ticks (0 = never).
                let play = |piped: bool, toggle: u32| {
                    let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
                    eng.skipper.interval_us = interval;
                    if piped {
                        eng.read_ahead();
                    }
                    let (mut msgs, mut sysex) = (vec![], vec![]);
                    let (mut per, mut n, mut ahead) = (vec![], 0, piped);
                    while let Some(tick) = eng.next_tick() {
                        n += 1;
                        if piped && toggle > 0 && n % toggle == 0 {
                            if ahead {
                                read_here(&mut eng);
                            } else {
                                eng.read_ahead();
                            }
                            ahead = !ahead;
                        }
                        let n0 = msgs.len();
                        eng.process_tick(tick, tick as u64 * 100, 100.0, &mut msgs);
                        per.push((tick, msgs[n0..].to_vec()));
                        sysex.extend(eng.sysex.drain(..).map(|x| (x.status, x.at, x.len)));
                    }
                    (msgs, sysex, eng.skipper.skipped, eng.notes_played, eng.peak_polyphony, eng.polyphony, per)
                };
                let want = play(false, 0);
                assert!(want.0.len() > 1000, "{name}");
                for toggle in [0, 37] {
                    let got = play(true, toggle);
                    // The first tick that differs, to see what went wrong.
                    if let Some(i) = want.6.iter().zip(&got.6).position(|(a, b)| a != b) {
                        panic!("{name}, interval {interval}, toggle {toggle}: {:?} played as {:?}", want.6[i], got.6[i]);
                    }
                    assert!(want == got, "{name}, interval {interval}, toggle {toggle}");
                }
            }
        }
    }

    /// What the engine sends for the whole song, 100 us a tick, with a skip interval; the
    /// parallel engine in windows of `span` ticks (0 = the serial one) and switching to the
    /// other every `toggle` windows (0 = never). Note-offs of a tick are by slot, as the
    /// parallel engine has them.
    fn engine_stream(song: &Arc<SongData>, interval: u64, threads: usize, span: u64, toggle: u32, eager: bool) -> (Vec<u32>, Vec<SysexRef>, u64, u32) {
        let mut eng = Engine::new(song.clone(), Cursor::seek(song, 0).cursor, Skipper::new(0, true));
        eng.skipper.interval_us = interval;
        let (mut all, mut batch, mut ends) = (vec![], vec![], vec![]);
        let time = |tick: u64, _: &mut usize| (tick * 100, 100.0f32);
        if span > 0 && toggle == 0 {
            eng.enter_parallel(threads);
            eng.par.as_mut().unwrap().eager = eager;
        }
        let mut step = 0;
        while let Some(first) = eng.next_tick() {
            step += 1;
            if toggle > 0 && step % toggle == 0 {
                if eng.par.is_some() {
                    eng.leave_parallel()
                } else {
                    eng.enter_parallel(threads);
                    eng.par.as_mut().unwrap().eager = eager;
                }
            }
            batch.clear();
            if eng.par.is_some() {
                ends.clear();
                eng.process_window(song, first + span.max(1), &time, &mut batch, &mut ends);
                assert!(ends.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1));
                assert_eq!(ends.last().map_or(0, |e| e.1) as usize, batch.len());
            } else {
                eng.process_tick(first, first as u64 * 100, 100.0, &mut batch);
                batch[..eng.off_count].sort_unstable_by_key(|&m| Skipper::slot(m as u8, (m >> 8) as u8));
            }
            all.extend_from_slice(&batch);
        }
        eng.leave_parallel();
        (all, eng.sysex, eng.notes_played, eng.polyphony)
    }

    #[test]
    fn the_parallel_engine_sends_what_the_serial_one_does() {
        let song = dense_song("par", 7);
        for interval in [0, 600, 2_000] {
            let want = engine_stream(&song, interval, 1, 0, 0, false);
            assert!(want.0.len() > 2_000 && !want.1.is_empty(), "{}", want.0.len());
            if interval > 0 {
                assert!(want.0.len() < engine_stream(&song, 0, 1, 0, 0, false).0.len(), "nothing was skipped");
            }
            for (threads, span, toggle) in [(1, 1, 0), (3, 1, 0), (3, 4, 0), (4, 25, 0), (8, 1000, 0), (3, 3, 5), (2, 20, 2)] {
                for eager in [false, true] {
                    let got = engine_stream(&song, interval, threads, span, toggle, eager);
                    assert!(got == want, "interval {interval}, {threads} threads, windows of {span} ticks, toggling every {toggle}, eager {eager}");
                }
            }
        }
    }

    /// Many notes at one tick with the same velocity and length (the plain two-byte records
    /// `same_tick_run` takes up to 16 at a time), broken up now and then by other notes and controllers.
    #[test]
    fn bulk_reads_of_plain_notes_match_one_by_one() {
        use crate::parser::{MidiFile, Plain, Progress};
        let mut x = 0x1234_5678_9ABC_DEF1u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut events: Vec<(u32, Vec<u8>)> = vec![];
        let mut tick = 0;
        for _ in 0..400 {
            tick += rnd(5) as u32 * 3;
            let (ch, vel, len) = (rnd(2) as u8, 90 + rnd(3) as u8, 5);
            for k in 0..rnd(70) as u8 {
                let (vel, len) = if rnd(40) == 0 { (1 + rnd(127) as u8, rnd(30) as u32) } else { (vel, len) };
                events.push((tick, vec![0x90 | ch, 20 + k, vel]));
                events.push((tick + len, vec![0x80 | ch, 20 + k, 0]));
            }
            if rnd(6) == 0 {
                events.push((tick, vec![0xB0, rnd(128) as u8, rnd(128) as u8]));
            }
        }
        events.sort_by_key(|e| e.0);
        let (mut trk, mut last) = (vec![], 0);
        for (t, data) in &events {
            let mut delta = vec![((t - last) & 0x7F) as u8];
            let mut d = (t - last) >> 7;
            while d > 0 {
                delta.push((d & 0x7F) as u8 | 0x80);
                d >>= 7;
            }
            trk.extend(delta.iter().rev());
            trk.extend_from_slice(data);
            last = *t;
        }
        let mut file = b"MThd".to_vec();
        file.extend_from_slice(&[0, 0, 0, 6, 0, 0, 0, 1, 0, 96]);
        file.extend_from_slice(b"MTrk");
        file.extend_from_slice(&(trk.len() as u32).to_be_bytes());
        file.extend_from_slice(&trk);
        let m = MidiFile::parse_stream(Box::new(Plain(std::io::Cursor::new(file))), 127, &Progress::default()).unwrap();

        let t = m.track(0);
        let (mut one, mut r) = (vec![], TrackReader::default());
        while let Some(x) = r.next(t) {
            one.push(x);
        }
        let (mut bulk, mut runs, mut short, mut r, mut keys) = (vec![], 0, 0, TrackReader::default(), [0u8; 16]);
        while let Some((tick, rec)) = r.next(t) {
            bulk.push((tick, rec));
            if matches!(rec, Record::Note { .. }) {
                while let Some((ch, vel, dur, n)) = r.same_tick_run(t, &mut keys) {
                    assert!((1..=16).contains(&n));
                    (runs, short) = (runs + 1, short + (n < 16) as u32);
                    bulk.extend(keys[..n].iter().map(|&key| (tick, Record::Note { ch, key, vel, dur })));
                }
            }
        }
        assert!(runs > 100, "only {runs} bulk reads");
        // The plain notes before a change of velocity or length, or a chunk's end, come in
        // runs shorter than 16.
        assert!(short > 100, "only {short} short runs");
        assert!(one == bulk, "the records differ");
    }

    #[test]
    fn budget_goes_to_the_keys_that_ask_for_more_than_their_share() {
        // Many keys at 1000 notes/s and one sparse key at 10/s; a slow synth (1 us per
        // message, 2 messages per note) can take 450K notes/s: 450 per key.
        let mut rates = vec![1000.0f32; 1000];
        rates.push(10.0);
        let share = fair_share(&rates, 450_000.0);
        assert!((share - 450.0).abs() < 1.0, "{share}");
        // Everything fits: nobody is capped (the share is at least the largest rate).
        assert!(fair_share(&rates, 2_000_000.0) >= 999.0);

        let costs = Costs { synth_ns: 1000.0, engine_ns: 0.0, msgs_per_note: 2.0, speed: 1.0 };
        let ask = |s: &mut Skipper| {
            for slot in 0..1000 {
                for _ in 0..5 {
                    s.note_on(slot, 0, Some(1), 0); // 5 in 5 ms = 1000/s
                }
            }
        };
        let mut s = Skipper::new(0, true);
        ask(&mut s);
        s.regulate(0, s.window_start + Duration::from_millis(5), costs);
        // 450 notes/s per key is one every 2.2 ms
        assert!((2_100..2_350).contains(&s.interval_us), "{}", s.interval_us);

        // A fast synth takes it all: no skipping.
        let mut s = Skipper::new(0, true);
        ask(&mut s);
        let fast = Costs { synth_ns: 50.0, ..costs };
        s.regulate(0, s.window_start + Duration::from_millis(5), fast);
        assert_eq!(s.interval_us, 0);

        // Falling further behind the clock shrinks the budget even if the model says all is well.
        let step = |s: &mut Skipper, lag| {
            ask(s);
            s.regulate(lag, s.window_start + Duration::from_millis(5), fast);
        };
        for i in 1..=20 {
            step(&mut s, 10_000 + i * 2_000);
        }
        assert!(s.interval_us > 0 && s.gain < 0.2, "{} {}", s.interval_us, s.gain);

        // A backlog that drains is not cut for again.
        let gain = s.gain;
        for i in (1..=20).rev() {
            step(&mut s, 10_000 + i * 2_000);
        }
        assert_eq!(s.gain, gain);

        // Back on time, the full budget returns within 0.4 s of 4 ms steps (not 1.2 s).
        for _ in 0..100 {
            step(&mut s, 0);
        }
        assert!(s.gain >= 1.0 && s.interval_us == 0, "{} {}", s.gain, s.interval_us);
    }

    #[test]
    fn decoding_leaves_a_quarter_of_the_time_for_sending() {
        // A million notes/s over 1000 keys. The plan is 0.9 s of each second; at 900 ns a note
        // decoding would take all of it. A quarter of it sends 112,500 notes/s: one every
        // 8.9 ms per key.
        let run = |engine_ns| {
            let mut s = Skipper::new(0, true);
            for slot in 0..1000 {
                for _ in 0..5 {
                    s.note_on(slot, 0, Some(1), 0);
                }
            }
            let costs = Costs { synth_ns: 1000.0, engine_ns, msgs_per_note: 2.0, speed: 1.0 };
            s.regulate(0, s.window_start + Duration::from_millis(5), costs);
            s.interval_us
        };
        assert!((8_700..9_100).contains(&run(900.0)), "{}", run(900.0));
        assert_eq!(run(5_000.0), run(900.0)); // however slow decoding is
        // Up to three quarters nothing changes: 0.9 - 0.45 s send 225,000 notes/s.
        assert!((4_350..4_550).contains(&run(450.0)), "{}", run(450.0));
    }

    #[test]
    fn lag_from_decoding_does_not_cut_the_sending() {
        // A million notes/s over 1000 keys, with the lag growing at every step.
        let run = |engine_ns| {
            let mut s = Skipper::new(0, true);
            let costs = Costs { synth_ns: 1000.0, engine_ns, msgs_per_note: 2.0, speed: 1.0 };
            for step in 1..=40 {
                for slot in 0..1000 {
                    for _ in 0..5 {
                        s.note_on(slot, 0, Some(1), 0);
                    }
                }
                s.regulate(step * 10_000, s.window_start + Duration::from_millis(5), costs);
            }
            s.interval_us
        };
        // Decoding takes all the time there is, or nearly: sending less wouldn't help, so it
        // keeps its quarter (112,500 notes/s).
        for engine_ns in [5_000.0, 700.0] {
            assert!((8_700..9_100).contains(&run(engine_ns)), "{engine_ns}: {}", run(engine_ns));
        }
        // Decoding is quick, so it's the synth that is behind: that is cut for.
        assert!(run(10.0) > 20_000, "{}", run(10.0));
    }

    /// Every way the engine can run, over a song with more ticks than 32 bits hold (see
    /// `song_past_32_bits`): each note must start on time.
    #[test]
    fn notes_past_32_bits_of_ticks_play_in_time() {
        let (song, want) = crate::song::tests::song_past_32_bits();
        let tempo = song.tempo.clone();
        let ons = |us: u64, msgs: &[u32], got: &mut Vec<(u64, u8)>| {
            got.extend(msgs.iter().filter(|&&m| m & 0xF0 == 0x90).map(|&m| (us, (m >> 8) as u8)));
        };
        for mode in ["serial", "reader", "parallel"] {
            let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
            match mode {
                "reader" => eng.read_ahead(),
                "parallel" => eng.enter_parallel(3),
                _ => {}
            }
            let (mut got, mut msgs, mut ends) = (vec![], vec![], vec![]);
            let time = |t, seg: &mut usize| (tempo.tick_to_time_with_cache(t, seg), tempo.us_per_tick(*seg));
            while let Some(tick) = eng.next_tick() {
                msgs.clear();
                ends.clear();
                if mode == "parallel" {
                    eng.process_window(&song, tick + 1_000, &time, &mut msgs, &mut ends);
                } else {
                    eng.process_tick(tick, 0, 0.0, &mut msgs);
                    ends.push((tick, msgs.len() as u32));
                }
                let mut from = 0;
                for &(t, to) in &ends {
                    ons(time(t, &mut 0).0, &msgs[from..to as usize], &mut got);
                    from = to as usize;
                }
                assert!(got.len() <= want.len(), "{mode}: notes are played again");
            }
            assert_eq!(got, want, "{mode}");
            assert_eq!(eng.polyphony, 0, "{mode}");
        }

        // From the middle, without and with a seek index.
        let from_us = 50_000_000;
        let later: Vec<_> = want.iter().copied().filter(|n| n.0 >= from_us).collect();
        for indexed in [false, true] {
            if indexed {
                let index = crate::seek::SeekIndex::build_with(&song, 300_000_000).expect("an index");
                assert!(index.resume(tempo.time_to_tick(from_us)).is_some());
                let _ = song.seek.set(index);
            }
            let mut got = vec![];
            walk_song(&song, from_us, u64::MAX, |us, msgs| ons(us, msgs, &mut got));
            assert_eq!(got, later, "indexed: {indexed}");
        }
    }

    /// The queue against a sorted list, with keys pushed as playback does (never before the one
    /// being played, in order at each key), below and across what 32 bits hold.
    #[test]
    fn the_queue_is_in_order_past_32_bits_and_no_bigger_below() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for (start, spread) in [(0, 50), (0, 1 << 20), ((1 << 32) - 500, 1_000), (0, 1 << 33), (3 << 32, 5 << 32)] {
            let mut heap = RadixHeap::new();
            let mut model = std::collections::BTreeMap::<u64, Vec<u32>>::new();
            let (mut now, mut id) = (start, 0u32);
            for _ in 0..3_000 {
                for _ in 0..rnd(4) {
                    // (often the same key again, whose items must keep their order)
                    let key = now + if rnd(3) == 0 { 0 } else { rnd(spread) / (1 << rnd(20)) };
                    heap.push(key, id);
                    model.entry(key).or_default().push(id);
                    assert_eq!(heap.last_at(key).copied(), Some(id));
                    id += 1;
                }
                let least = model.first_key_value().map(|(&k, _)| k);
                assert_eq!(heap.peek_min(), least);
                assert_eq!(heap.len(), model.values().map(Vec::len).sum::<usize>());
                let limit = now + rnd(spread);
                let below = heap.min_key_below(limit);
                assert_eq!(below, least.filter(|&k| k < limit), "below {limit}");
                // (a key that was found is taken before anything else is pushed)
                if below.is_none() && rnd(2) == 0 { continue }
                assert_eq!(heap.min_key_below(u64::MAX), least);
                let Some((key, want)) = model.pop_first() else { continue };
                let mut got = vec![];
                heap.take_min(&mut got);
                assert_eq!(got, want, "at {key}");
                now = key;
            }
        }

        let mut heap = RadixHeap::new();
        heap.push(1, Off::Run(0, 1));
        assert_eq!(std::mem::size_of_val(&heap.buckets[1][0]), 12);
        assert_eq!(std::mem::size_of::<crate::seek::LongNote>(), 16);
    }
}
