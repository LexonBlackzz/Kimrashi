use std::path::Path;
use std::sync::Arc;

use crate::parser::{MidiFile, ParseError};
pub use crate::tempo::TempoMap;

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
        if let Some(damage) = &midi.damage {
            eprintln!("{}: damaged file, playing what is there: {damage}", path_ref.display());
        }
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
        assert_eq!(song.tempo.tick_to_time_with_cache(4_500_000, &mut Default::default()), 93_750);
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
        assert_eq!(song.tempo.tick_to_time_with_cache(3_400_000_000, &mut Default::default()), 7_083_333);
        assert_eq!(song.tempo.duration_us(), 7_291_666 + 3_000_000);
    }

    #[test]
    fn notes_past_32_bits_of_ticks_are_drawn_in_time() {
        let (song, want) = song_past_32_bits();
        let mut readers = vec![crate::parser::Place::default(); song.midi.tracks.len()];
        let mut got: Vec<_> = crate::decode_notes(&song, &mut readers, 0, song.tempo.duration_us()).notes
            .iter().map(|n| (n.start_us, n.pitch)).collect();
        got.sort();
        assert_eq!(got, want);
    }
}
