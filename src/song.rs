use std::path::Path;
use std::sync::Arc;

use crate::parser::{MidiFile, ParseError};

/// One tempo, from `start_tick` to where the next segment starts.
#[derive(Clone, Copy, Debug)]
struct TempoSegment {
    start_tick: u64,
    /// Its time in units of 1/division µs. A tick is a whole number of them at any tempo, so
    /// nothing is rounded and millions of segments shorter than a microsecond still add up.
    start: u64,
    us_per_quarter: u32,
}

impl TempoSegment {
    /// The time of a tick in it, in the same units (they last for centuries, then saturate).
    #[inline]
    fn at(&self, tick: u64) -> u64 {
        self.start.saturating_add((tick - self.start_tick).saturating_mul(self.us_per_quarter as u64))
    }
}

#[derive(Clone, Debug)]
pub struct TempoMap {
    /// By tick; the first is at tick 0.
    segments: Vec<TempoSegment>,
    division: u64,
    /// 2^64 / division, to divide by multiplying (see `us`).
    inverse: u64,
    duration_ticks: u64,
    duration_us: u64,
}

impl TempoMap {
    pub fn from_midi(midi: &MidiFile) -> Self {
        let division = midi.division as u64;
        let mut tempos = vec![(0, 500_000)];
        // A zero tempo would divide by zero in tick/time conversions.
        tempos.extend(midi.tempos.iter().map(|&(tick, t)| (tick, t.max(1))));
        tempos.sort_by_key(|t| t.0); // stable: of several at a tick, the last counts

        let mut segments: Vec<TempoSegment> = Vec::with_capacity(tempos.len());
        for (tick, us_per_quarter) in tempos {
            match segments.last_mut() {
                Some(last) if last.start_tick == tick => last.us_per_quarter = us_per_quarter,
                last => {
                    let start = last.map_or(0, |l| l.at(tick));
                    segments.push(TempoSegment { start_tick: tick, start, us_per_quarter });
                }
            }
        }

        // 3 more seconds at the end of the song let trailing notes and reverb decay.
        const END_BUFFER_US: u64 = 3_000_000;
        let last = segments[segments.len() - 1];
        let end_tick = midi.end_tick.max(last.start_tick);
        Self {
            duration_ticks: end_tick + END_BUFFER_US * division / last.us_per_quarter as u64,
            duration_us: last.at(end_tick) / division + END_BUFFER_US,
            inverse: u64::MAX / division,
            division,
            segments,
        }
    }

    /// `units / division`. This runs for every note, and a 64-bit division is slow on older CPUs.
    /// Exact for the first 2^64 / division units (hours, even at the finest division), and at
    /// most a microsecond less after that.
    #[inline]
    fn us(&self, units: u64) -> u64 {
        ((units as u128 + 1) * self.inverse as u128 >> 64) as u64
    }

    /// `cached_idx` is a hint, the segment found last: neighbouring ticks are quick to look up.
    #[inline]
    pub fn tick_to_time_with_cache(&self, tick: u64, cached_idx: &mut usize) -> u64 {
        let segments = &self.segments[..];
        let has = |i: usize| segments[i].start_tick <= tick && segments.get(i + 1).is_none_or(|next| tick < next.start_tick);
        if *cached_idx >= segments.len() || !has(*cached_idx) {
            *cached_idx = self.find(tick, *cached_idx);
        }
        self.us(segments[*cached_idx].at(tick)).min(self.duration_us)
    }

    /// The segment `tick` is in: among the few around `near`, else anywhere.
    fn find(&self, tick: u64, near: usize) -> usize {
        let len = self.segments.len();
        let (mut from, mut to) = (near.min(len - 1).saturating_sub(8), near.saturating_add(8).min(len));
        if self.segments[from].start_tick > tick || self.segments.get(to).is_some_and(|next| next.start_tick <= tick) {
            (from, to) = (0, len);
        }
        from + self.segments[from..to].partition_point(|s| s.start_tick <= tick) - 1
    }

    /// The last tick that is not after `time_us`.
    pub fn time_to_tick(&self, time_us: u64) -> u64 {
        if time_us >= self.duration_us {
            return self.duration_ticks;
        }
        let units = time_us.saturating_mul(self.division);
        let seg = self.segments[self.segments.partition_point(|s| s.start <= units) - 1];
        seg.start_tick + (units - seg.start) / seg.us_per_quarter as u64
    }

    pub fn duration_us(&self) -> u64 {
        self.duration_us
    }

    /// Microseconds per tick in segment `idx` (as left by `tick_to_time_with_cache`).
    pub fn us_per_tick(&self, idx: usize) -> f32 {
        self.segments.get(idx).map_or(0.0, |s| s.us_per_quarter as f32 / self.division as f32)
    }
}

pub struct SongData {
    pub path: String,
    pub midi: Arc<MidiFile>,
    pub tempo: Arc<TempoMap>,
    /// Wall time of the whole load (open, parse, tempo map).
    pub load_time: std::time::Duration,
    /// Built in the background after loading, for files big enough to need it (see `seek`).
    pub seek: std::sync::OnceLock<crate::seek::SeekIndex>,
}

impl SongData {
    /// `vel_levels` and `progress`: see `MidiFile::open_and_parse`.
    pub fn load<P: AsRef<Path>>(
        path: P,
        vel_levels: u8,
        progress: &crate::parser::Progress,
    ) -> Result<Arc<Self>, ParseError> {
        let start = std::time::Instant::now();
        let path_ref = path.as_ref();
        let midi = MidiFile::open_and_parse(path_ref, vel_levels, progress)?;
        let song = Self::from_midi(path_ref.to_string_lossy().into_owned(), midi, start.elapsed());
        if song.midi.note_count >= crate::seek::MIN_NOTES && std::env::var_os("KIM_NO_SEEK_INDEX").is_none() {
            let song = song.clone();
            let _ = std::thread::Builder::new().name("seek-index".into()).spawn(move || {
                if let Some(index) = crate::seek::SeekIndex::build(&song) { let _ = song.seek.set(index); }
            });
        }
        Ok(song)
    }

    /// A song from a parsed MIDI, without the seek index `load` adds to big ones.
    pub fn from_midi(path: String, midi: MidiFile, load_time: std::time::Duration) -> Arc<Self> {
        let tempo = Arc::new(TempoMap::from_midi(&midi));
        Arc::new(SongData { path, midi: Arc::new(midi), tempo, load_time, seek: Default::default() })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A song at 480 ticks per quarter from its tracks' raw events.
    pub(crate) fn song(bodies: &[Vec<u8>]) -> Arc<SongData> {
        let mut file = b"MThd\0\0\0\x06\0\x01".to_vec();
        file.extend_from_slice(&(bodies.len() as u16).to_be_bytes());
        file.extend_from_slice(&480u16.to_be_bytes());
        for body in bodies {
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(body.len() as u32).to_be_bytes());
            file.extend_from_slice(body);
        }
        let midi = MidiFile::parse_stream(crate::parser::Plain(std::io::Cursor::new(file)), 127, &Default::default()).unwrap();
        SongData::from_midi(String::new(), midi, Default::default())
    }

    /// An event `delta` ticks on. A delta holds 28 bits, so a longer one takes empty texts.
    pub(crate) fn event(body: &mut Vec<u8>, mut delta: u64, bytes: &[u8]) {
        while delta >= 1 << 28 {
            body.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0x7F, 0xFF, 1, 0]);
            delta -= (1 << 28) - 1;
        }
        for shift in [21, 14, 7] {
            if delta >> shift != 0 { body.push((delta >> shift) as u8 | 0x80); }
        }
        body.push(delta as u8 & 0x7F);
        body.extend_from_slice(bytes);
    }

    /// 39 s at 120 BPM, then 60 million BPM (480 ticks a microsecond) up to tick 9.1 billion, more
    /// than twice what 32 bits hold. Notes: every 100 million ticks on one track, and a single one
    /// near the end of another that is silent for longer than 32 bits of ticks. With the song,
    /// every note's (start in µs, key) in order.
    pub(crate) fn song_past_32_bits() -> (Arc<SongData>, Vec<(u64, u8)>) {
        const FAST: u64 = 37_440;
        let us = |tick: u64| if tick < FAST { tick * 500_000 / 480 } else { 39_000_000 + (tick - FAST) / 480 };
        let (mut tempo, mut many, mut late) = (vec![], vec![], vec![]);
        event(&mut tempo, 0, &[0xFF, 0x51, 3, 0x07, 0xA1, 0x20]);
        event(&mut tempo, FAST, &[0xFF, 0x51, 3, 0, 0, 1]);
        let mut want = vec![];
        for i in 0..=90u64 {
            let key = 30 + i as u8;
            event(&mut many, if i == 0 { 0 } else { 100_000_000 - 240 }, &[0x90, key, 100]);
            event(&mut many, 240, &[0x80, key, 0]);
            want.push((us(i * 100_000_000), key));
        }
        event(&mut late, 9_050_000_000, &[0x91, 20, 100]);
        event(&mut late, 240, &[0x81, 20, 0]);
        want.insert(91, (us(9_050_000_000), 20));
        want.sort();
        (song(&[tempo, many, late]), want)
    }

    #[test]
    fn tempo_changes_less_than_a_microsecond_apart_add_up() {
        // 45 ticks at 10 us a quarter: 0.9375 us each, 93.75 ms in all.
        let mut tempo = vec![];
        for _ in 0..100_000 {
            event(&mut tempo, 0, &[0xFF, 0x51, 3, 0, 0, 10]);
            event(&mut tempo, 45, &[0xFF, 0x51, 3, 0, 0, 10]);
        }
        let song = song(&[tempo]);
        assert_eq!(song.tempo.tick_to_time_with_cache(4_500_000, &mut 0), 93_750);
        assert_eq!(song.tempo.time_to_tick(93_750), 4_500_000);
        assert_eq!(song.tempo.duration_us(), 3_093_750);
    }

    #[test]
    fn the_time_after_the_last_note_does_not_overflow_the_ticks() {
        // Ends at tick 3.5 billion; the 3 s after it are 1.44 billion ticks more.
        let (mut tempo, mut notes) = (vec![], vec![]);
        event(&mut tempo, 0, &[0xFF, 0x51, 3, 0, 0, 1]);
        event(&mut notes, 3_400_000_000, &[0x90, 60, 100]);
        event(&mut notes, 100_000_000, &[0x80, 60, 0]);
        let song = song(&[tempo, notes]);
        assert_eq!(song.tempo.tick_to_time_with_cache(3_400_000_000, &mut 0), 7_083_333);
        assert_eq!(song.tempo.duration_us(), 7_291_666 + 3_000_000);
    }

    #[test]
    fn notes_past_32_bits_of_ticks_are_drawn_in_time() {
        let (song, want) = song_past_32_bits();
        let mut readers = vec![crate::parser::TrackReader::default(); song.midi.tracks.len()];
        let mut got: Vec<_> = crate::decode_notes(&song, &mut readers, 0, song.tempo.duration_us()).notes
            .iter().map(|n| (n.start_us, n.pitch)).collect();
        got.sort();
        assert_eq!(got, want);
    }
}
