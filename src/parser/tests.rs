use super::*;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Pieces of `piece` bytes, for every track longer than that; notes may be held for good.
const fn pieces_of(piece: usize) -> Sizes {
    Sizes { whole: piece, piece, held: usize::MAX / 2 }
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

/// Load a file's bytes as an archive's; tracks up to `hot_max` are looked at for copies.
fn load(file: &[u8], sizes: Sizes, hot_max: usize, threads: usize) -> Result<MidiFile, ParseError> {
    MidiFile::parse_stream_with(Plain(file), 127, sizes, hot_max, 1 << 20, threads, &Progress::default())
}

/// One raw track, loaded.
fn pack_one(raw: &[u8]) -> MidiFile {
    load(&file_of(&[raw]), SIZES, HOT_MAX, 1).unwrap()
}

/// What a raw track should pack to.
struct Expected {
    records: Vec<(u64, Record)>,
    tempos: Tempos,
    end_tick: u64,
}

/// Notes struck at once have no order among themselves: they are put into one.
fn in_order(mut records: Vec<(u64, Record)>) -> Vec<(u64, Record)> {
    let note = |r: &(u64, Record)| matches!(r.1, Record::Note { .. }).then_some(r.0);
    for together in records.chunk_by_mut(|a, b| note(a).is_some() && note(a) == note(b)) {
        together.sort_by_key(|r| match r.1 {
            Record::Note { ch, key, vel, dur } => (ch, key, vel, dur),
            _ => (0, 0, 0, None),
        });
    }
    records
}

fn decode(m: &MidiFile, i: usize) -> Vec<(u64, Record)> {
    in_order(m.track(i).records().map(|(tick, mut rec)| {
        if let Record::Sysex { at, len, status } = &mut rec {
            // the payload is all 0x55 in these tracks; its place in the store is not the point
            assert!(m.sysex(*at, *len).iter().all(|&b| b == 0x55) && *status == 0xF0);
            *at = 0;
        }
        (tick, rec)
    }).collect())
}

/// Equal, or where they aren't.
#[track_caller]
fn same(got: &[(u64, Record)], want: &[(u64, Record)], what: &str) {
    let at = got.iter().zip(want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
    let near = |r: &[(u64, Record)]| r[at.saturating_sub(2)..r.len().min(at + 3)].iter().map(|r| format!("\n  {r:?}")).collect::<String>();
    assert!(got == want, "{what}: at {at} of {} and {}: {}\ninstead of {}", got.len(), want.len(), near(got), near(want));
}

fn notes_in(records: &[(u64, Record)]) -> u64 {
    records.iter().filter(|r| matches!(r.1, Record::Note { .. })).count() as u64
}

/// A random raw track (overlapping notes on a few keys, controllers, running status,
/// tempo, long meta and sysex payloads) and what packing it should give, with the
/// note-offs paired to note-ons the slow, obvious way.
fn random_track(rng: &mut Rng, events: usize) -> (Vec<u8>, Expected) {
    let mut raw = vec![];
    let mut want = Expected { records: vec![], tempos: Tempos::default(), end_tick: 0 };
    let mut open: HashMap<(u8, u8), std::collections::VecDeque<usize>> = Default::default();
    let (mut tick, mut prev_status) = (0u64, 0u8);
    for _ in 0..events {
        let delta = match rng.below(10) {
            0 => rng.below(300_000),
            1..=4 => 0,
            _ => rng.below(8),
        };
        tick += delta;
        put_vlv(&mut raw, delta);
        let (ch, key) = (rng.below(5) as u8, 60 + rng.below(4) as u8);
        let omit = rng.below(2) == 0; // running status, when the status repeats
        let mut channel = |raw: &mut Vec<u8>, status: u8, data: &[u8]| {
            if status != prev_status || !omit {
                raw.push(status);
            }
            prev_status = status;
            raw.extend_from_slice(data);
        };
        match rng.below(15) {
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
                    let from = want.records[i].0;
                    let Record::Note { dur, .. } = &mut want.records[i].1 else { unreachable!() };
                    *dur = Some((tick - from) as u32);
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
                // other meta or sysex, sometimes longer than a piece
                let n = if rng.below(4) == 0 { 100 + rng.below(200) } else { rng.below(20) } as usize;
                let sysex = rng.below(2) != 0;
                raw.extend_from_slice(if sysex { &[0xF0] } else { &[0xFF, 0x01] });
                if sysex && n > 0 {
                    want.records.push((tick, Record::Sysex { status: 0xF0, at: 0, len: n as u32 }));
                }
                put_vlv(&mut raw, n as u64);
                raw.resize(raw.len() + n, 0x55);
                prev_status = 0;
            }
        }
    }
    want.end_tick = tick;
    want.records = in_order(want.records);
    (raw, want)
}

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
    use Record::*;
    let want = [
        (0, Note { ch: 0, key: 60, vel: 100, dur: Some(20) }),
        (10, Note { ch: 0, key: 60, vel: 90, dur: Some(20) }),
        (20, Other { status: 0xB3, d1: 7, d2: 99 }),
        (20, Other { status: 0xC3, d1: 5, d2: 0 }),
        (158, Note { ch: 1, key: 67, vel: 1, dur: None }),
    ];
    assert_eq!(m.track(0).records().collect::<Vec<_>>(), want);
    // (wait, head, flags, velocity, length, head, key; the second C4 only has a new velocity)
    assert_eq!((m.logical_bytes, m.chords, m.moments), (7 + 5 + 5 + 4 + 8, 3, 3));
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
fn velocity_levels() {
    for v in 1..=127 {
        assert_eq!(quantize_velocity(v, 127), v);
        assert_eq!(quantize_velocity(v, 1), 127);
        let q = quantize_velocity(v, 8);
        assert!(q >= v && q - v < 16, "{v} -> {q}");
    }
    assert_eq!((quantize_velocity(64, 2), quantize_velocity(65, 2)), (64, 127));
    // A chord of two velocities is one chord with fewer levels.
    let file = file_of(&[&[0, 0x90, 60, 100, 0, 0x90, 64, 101, 9, 0x80, 60, 0, 0, 0x80, 64, 0]]);
    let m = MidiFile::parse_stream(Plain(&file[..]), 1, &Progress::default()).unwrap();
    assert_eq!((m.note_count, m.chords), (2, 1));
    assert!(m.track(0).records().all(|(_, r)| matches!(r, Record::Note { vel: 127, dur: Some(9), .. })));
}

#[test]
fn repeated_passages_are_stored_once() {
    // 3 tracks: the same 2000-note pattern twice, and once more with other velocities.
    let track = |vel: u8| (0..2000u32).flat_map(|i| {
        let key = 30 + (i * 7 % 60) as u8;
        [0x00, 0x90, key, vel, 0x05, 0x80, key, 0]
    }).collect::<Vec<u8>>();
    let m = load(&file_of(&[&track(100), &track(100), &track(90)]), SIZES, HOT_MAX, 2).unwrap();
    assert_eq!((m.note_tracks, m.channels_used), (3, 0b1)); // all on channel 0
    assert!((m.store.len() as u64) < m.logical_bytes / 2, "{} of {}", m.store.len(), m.logical_bytes);
    for (i, vel) in [100, 100, 90].into_iter().enumerate() {
        let want = (0..2000).map(|n| (n * 5, Record::Note { ch: 0, key: 30 + (n * 7 % 60) as u8, vel, dur: Some(5) }));
        assert!(m.track(i).records().eq(want), "track {i}");
    }
}

/// A 256-key file: keys 128..=255 are the whole note byte after an explicit status. They keep
/// their key, and ordinary notes around them are unaffected.
#[test]
fn keys_above_127_survive_packing() {
    let keys = [60u8, 128, 200, 255, 127, 130, 255, 61];
    let (mut raw, mut want) = (vec![], vec![]);
    for round in 0..40 {
        for (i, &key) in keys.iter().enumerate() {
            let ch = (i % 2) as u8;
            // note-on, note-off after 5 ticks (now and then as a note-on with velocity 0)
            raw.extend_from_slice(&[0x00, 0x90 | ch, key, 100, 0x05]);
            raw.extend_from_slice(&if i % 3 == 0 { [0x90 | ch, key, 0] } else { [0x80 | ch, key, 64] });
            want.push(((round * 8 + i as u64) * 5, Record::Note { ch, key, vel: 100, dur: Some(5) }));
        }
    }
    // a controller value with the high bit set stays 7 bits, and a wait of two bytes
    raw.extend_from_slice(&[0x00, 0xB0, 7, 0x85, 0x81, 0x00, 0x90, 250, 90, 0x01, 0x80, 250, 0]);
    want.push((1600, Record::Other { status: 0xB0, d1: 7, d2: 5 }));
    want.push((1728, Record::Note { ch: 0, key: 250, vel: 90, dur: Some(1) }));
    for sizes in [SIZES, pieces_of(64), pieces_of(300)] {
        let m = load(&file_of(&[&raw]), sizes, 0, 3).unwrap();
        assert_eq!((m.pitch_range, m.note_count), (Some((60, 255)), 321), "{sizes:?}");
        same(&decode(&m, 0), &want, &format!("{sizes:?}"));
    }
}

/// In one go or in pieces so small that nearly every event is next to a cut, on one thread or
/// several.
#[test]
fn packing_matches_a_naive_model() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for seed in 0..200 {
        let events = if seed % 40 == 0 { 5000 } else { 1 + rng.below(300) as usize };
        let (raw, want) = random_track(&mut rng, events);
        let file = file_of(&[&raw]);
        for (sizes, threads) in [(SIZES, 1), (pieces_of(16), 3), (pieces_of(100), 1), (pieces_of(1000), 4)] {
            let m = load(&file, sizes, 0, threads).unwrap();
            same(&decode(&m, 0), &want.records, &format!("seed {seed}, {sizes:?}"));
            assert_eq!((&*m.tempos, m.end_tick, m.note_count), (&want.tempos, want.end_tick, notes_in(&want.records)), "seed {seed}, {sizes:?}");
        }
    }
}

#[test]
fn file_stream_and_big_tracks_load_the_same() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let tracks = [2000, 3, 800].map(|events| random_track(&mut rng, events));
    let file = file_of(&[&tracks[0].0, &tracks[1].0, &tracks[2].0]);
    let notes: u64 = tracks.iter().map(|t| notes_in(&t.1.records)).sum();
    let end = tracks.iter().map(|t| t.1.end_tick).max().unwrap();
    let check = |m: MidiFile, progress: &Progress, what: &str| {
        for (i, (_, want)) in tracks.iter().enumerate() {
            same(&decode(&m, i), &want.records, &format!("{what}, track {i}"));
        }
        assert_eq!((m.note_count, m.end_tick, m.file_bytes, m.tracks.len()), (notes, end, file.len() as u64, 3), "{what}");
        assert_eq!((progress.notes.load(Relaxed), progress.midi_bytes.load(Relaxed)), (notes, file.len() as u64 - 14), "{what}");
        assert_eq!((progress.live_notes.load(Relaxed), progress.live_bytes.load(Relaxed)), (0, 0), "{what}");
    };
    let path = std::env::temp_dir().join(format!("fmp_parser_test_{}.mid", std::process::id()));
    std::fs::write(&path, &file).unwrap();
    for (sizes, threads) in [(SIZES, 2), (pieces_of(50), 1), (pieces_of(50), 5), (pieces_of(3000), 3)] {
        let progress = Progress::default();
        let m = MidiFile::open_and_parse_with(&path, 127, sizes, threads, &progress).unwrap();
        // (what was read, for the progress bar: nothing twice)
        let read = progress.bytes.load(Relaxed);
        assert!((file.len() as u64 - 14 - 3 * 8..=file.len() as u64).contains(&read), "{read} of {}", file.len());
        check(m, &progress, &format!("file, {sizes:?}, {threads} threads"));
    }
    let _ = std::fs::remove_file(&path);
    // looked at for copies: all tracks, some, none
    for hot_max in [usize::MAX, 1000, 0] {
        for (sizes, held_max, threads) in [(pieces_of(50), 100, 1), (pieces_of(1000), 1 << 20, 4), (SIZES, 100, 2)] {
            let what = format!("hot_max {hot_max}, {sizes:?}, {held_max} bytes held");
            let progress = Progress::default();
            check(MidiFile::parse_stream_with(Plain(&file[..]), 127, sizes, hot_max, held_max, threads, &progress).expect(&what), &progress, &what);
            // Broken off in the middle of any track: what is there loads, and it does end.
            for len in (22..file.len()).step_by(997) {
                assert!(MidiFile::parse_stream_with(Plain(&file[..len]), 127, sizes, hot_max, held_max, threads, &Progress::default()).unwrap().damage.is_some());
            }
        }
    }
    // Tracks whose length nobody knows before they end.
    for sizes in [SIZES, pieces_of(50), pieces_of(1000)] {
        let progress = Progress::default();
        let m = MidiFile::from_tracks_with(96, tracks.iter().map(|t| &t.0[..]).collect(), 127, sizes, 3, &progress).unwrap();
        check(m, &progress, &format!("tracks, {sizes:?}"));
    }
}

/// How big the pieces are changes nothing, nor how many threads there are.
#[test]
fn the_same_song_is_stored_the_same_way_by_any_number_of_threads() {
    let mut rng = Rng(0x3141_5926_5358_9793);
    let tracks: Vec<_> = [100, 20_000, 100, 100, 9000].map(|events| random_track(&mut rng, events)).into();
    let file = file_of(&tracks.iter().map(|t| &t.0[..]).collect::<Vec<_>>());
    let mut stored = vec![];
    for threads in [1, 2, 3, 8, 8, 8, 20] {
        let m = load(&file, pieces_of(5000), 10_000, threads).unwrap();
        for (i, (_, want)) in tracks.iter().enumerate() {
            same(&decode(&m, i), &want.records, &format!("{threads} threads, track {i}"));
        }
        stored.push((m.store.len(), m.chunks.len(), m.logical_bytes, m.tracks.iter().map(|t| t.len()).collect::<Vec<_>>()));
    }
    assert!(stored.iter().all(|s| *s == stored[0]), "{stored:?}");
}

/// Chords so big that most cuts are inside one: put together again they are found to be repeats.
#[test]
fn a_chord_that_was_cut_is_stored_as_if_it_wasnt() {
    let mut rng = Rng(0x5EED_CAFE_F00D_0001);
    let mut passage = vec![];
    for _ in 0..30 {
        let keys: Vec<[u8; 2]> = (0..3000).map(|_| [30 + rng.below(60) as u8, 50 + rng.below(4) as u8]).collect();
        passage.extend(keys.iter().enumerate().flat_map(|(i, k)| [if i == 0 { 3 } else { 0 }, 0x90, k[0], k[1]]));
        passage.extend(keys.iter().enumerate().flat_map(|(i, k)| [if i == 0 { 5 } else { 0 }, 0x80, k[0], 0]));
    }
    let file = file_of(&[&passage.repeat(40)]);
    let whole = load(&file, Sizes { whole: usize::MAX, ..SIZES }, usize::MAX, 1).unwrap();
    for piece in [100_000, 33_333] {
        let m = load(&file, pieces_of(piece), 0, 4).unwrap();
        assert!(decode(&m, 0) == decode(&whole, 0), "pieces of {piece}");
        assert!(m.store.len() < whole.store.len() * 5 / 4, "{} bytes in pieces of {piece}, {} in one", m.store.len(), whole.store.len());
    }
}

/// Tracks made to be cut wrong: SysEx full of what looks like notes, notes without a status, or
/// far more notes at one tick than are searched for its end.
#[test]
fn a_wrong_guess_where_to_cut_only_takes_time() {
    let looks_like_notes = [&[0, 0xF0, 0x9F, 0x20][..], &[3, 0x90, 61, 50, 2, 0x80, 61, 0].repeat(500)].concat();
    let sysex = [&looks_like_notes[..], &[5, 0x90, 60, 100, 5, 0x80, 60, 0]].concat().repeat(30);
    let no_status = [&[0, 0x90, 60, 100][..], &[7, 60, 0, 0, 60, 100].repeat(20_000)].concat();
    let at_once = [[0, 0x90, 60, 100].repeat(9000), [&[9, 0x80, 60, 0][..], &[0, 0x80, 60, 0].repeat(8999)].concat()].concat().repeat(3);
    for (name, raw, wrong) in [("sysex", sysex, true), ("no status", no_status, true), ("at once", at_once, false)] {
        let file = file_of(&[&raw]);
        let want = load(&file, SIZES, HOT_MAX, 1).unwrap();
        let list = |m: &MidiFile| in_order(m.track(0).records().map(|(tick, r)| (tick, match r {
            Record::Sysex { status, at, len } => {
                assert!(m.sysex(at, len) == &looks_like_notes[4..]);
                Record::Sysex { status, at: 0, len }
            }
            r => r,
        })).collect());
        for (sizes, threads) in [(pieces_of(1500), 4), (pieces_of(10_000), 1), (pieces_of(10_000), 6)] {
            let progress = Progress::default();
            let m = MidiFile::parse_stream_with(Plain(&file[..]), 127, sizes, 0, 1 << 20, threads, &progress).unwrap();
            assert_eq!(progress.wrong_cuts.load(Relaxed) > 0, wrong, "{name}, {sizes:?}");
            assert!(list(&m) == list(&want), "{name}, {sizes:?}");
            assert_eq!((m.note_count, m.end_tick), (want.note_count, want.end_tick), "{name}, {sizes:?}");
        }
    }
}

/// One note under many others for the whole song, and one that is never released.
#[test]
fn notes_ring_over_many_pieces() {
    let others = [1, 0x91, 60, 100, 1, 0x81, 60, 0];
    let (n, long) = (5000u64, [0, 0x90, 30, 90, 0, 0x90, 40, 91]);
    let file = file_of(&[&[&long[..], &others.repeat(n as usize), &[1, 0x80, 30, 0]].concat()]);
    let ends = |m: &MidiFile| m.track(0).records().filter_map(|r| match r.1 { Record::Note { ch: 0, key, dur, .. } => Some((key, dur)), _ => None }).collect::<Vec<_>>();
    for threads in [1, 4] {
        let m = load(&file, pieces_of(400), 0, threads).unwrap();
        assert_eq!(ends(&m), [(30, Some(2 * n as u32 + 1)), (40, None)]);
        assert_eq!(m.note_count, n + 2);
        // Held for more than 10 pieces: they end there, the same with any number of threads.
        let m = load(&file, Sizes { held: 10, ..pieces_of(400) }, 0, threads).unwrap();
        let ends = ends(&m);
        assert!(ends[0].1 == ends[1].1 && (900..1300).contains(&ends[0].1.unwrap()), "{ends:?}");
        assert_eq!(m.note_count, n + 2);
        assert!(m.track(0).records().all(|r| !matches!(r.1, Record::Note { ch: 1, dur, .. } if dur != Some(1))));
    }
}

/// A byte changed or the end missing: whatever comes of it, in pieces it is the same.
#[test]
fn a_damaged_track_is_read_the_same_in_pieces() {
    let mut rng = Rng(0x0DDB_1A5E_5BAD_5EED);
    let mut damaged = 0;
    for seed in 0..400 {
        let events = 50 + rng.below(400) as usize;
        let (mut raw, _) = random_track(&mut rng, events);
        if rng.below(4) == 0 {
            raw.truncate(1 + rng.below(raw.len() as u64 - 1) as usize);
        }
        for _ in 0..rng.below(4) {
            let at = rng.below(raw.len() as u64) as usize;
            raw[at] = rng.below(256) as u8;
        }
        let file = file_of(&[&raw]);
        let read = |sizes, threads| load(&file, sizes, 0, threads).map_err(|e| e.0).map(|m| {
            let records = m.track(0).records().map(|(tick, r)| match r {
                Record::Sysex { status, at, len } => (tick, Record::Sysex { status, at: m.sysex(at, len).iter().map(|&b| b as usize).sum(), len }),
                r => (tick, r),
            }).collect();
            (in_order(records), m.end_tick, m.note_count, m.damage)
        });
        let want = read(SIZES, 1);
        for (sizes, threads) in [(pieces_of(40), 2), (pieces_of(500), 3)] {
            assert_eq!(read(sizes, threads), want, "seed {seed}, {sizes:?}");
        }
        damaged += want.unwrap().3.is_some() as u32;
    }
    assert!((100..350).contains(&damaged), "{damaged}");
}

/// A file that ends too early plays as far as it goes, however it is read.
#[test]
fn a_file_cut_off_anywhere_loads_what_is_there() {
    let mut rng = Rng(0xC07_0FF);
    let path = std::env::temp_dir().join(format!("fmp_cut_test_{}.mid", std::process::id()));
    let mut cut_tracks = 0;
    for round in 0..60 {
        let tracks: Vec<_> = (0..4).map(|_| { let n = 20 + rng.below(300) as usize; random_track(&mut rng, n).0 }).collect();
        let raw: Vec<&[u8]> = [0, 1, 0, 2, 3].iter().map(|&t: &usize| &tracks[t][..]).collect();
        let file = file_of(&raw);
        // (some of them between two tracks, or in the 8 bytes a track begins with)
        let ends: Vec<usize> = raw.iter().scan(14, |at, t| { *at += 8 + t.len(); Some(*at) }).collect();
        let at = match round % 6 {
            0 => ends[rng.below(4) as usize],
            1 => ends[rng.below(4) as usize] + 1 + rng.below(8) as usize,
            _ => 22 + rng.below(file.len() as u64 - 22) as usize,
        };
        let whole = ends.iter().filter(|&&e| e <= at).count();
        let start = if whole == 0 { 14 } else { ends[whole - 1] };
        let part = (at >= start + 8).then(|| &raw[whole][..at - start - 8]);
        cut_tracks += part.is_some() as usize;
        let there: Vec<&[u8]> = raw[..whole].iter().copied().chain(part).collect();
        // The same tracks in a file that promises no more than that.
        let want = load(&file_of(&there), SIZES, HOT_MAX, 1).unwrap();
        let says = match (part.is_some(), 5 - there.len()) {
            (true, 0) => "1 track cut short".to_string(),
            (true, n) => format!("1 track cut short, {n} of 5 tracks missing"),
            (false, n) => format!("{n} of 5 tracks missing"),
        };
        let short = &file[..at];
        let check = |m: Result<MidiFile, ParseError>, what: &str| {
            let m = m.unwrap_or_else(|e| panic!("round {round}, {what}: {e}"));
            assert_eq!((m.tracks.len(), m.source_tracks), (there.len(), there.len()), "round {round}, {what}");
            assert_eq!(m.damage.as_deref(), Some(&says[..]), "round {round}, {what}");
            assert_eq!((m.note_count, m.end_tick, &m.tempos), (want.note_count, want.end_tick, &want.tempos), "round {round}, {what}");
            for i in 0..there.len() {
                same(&decode(&m, i), &decode(&want, i), &format!("round {round}, {what}, track {i}"));
            }
        };
        std::fs::write(&path, short).unwrap();
        for (sizes, threads) in [(SIZES, 2), (pieces_of(40), 3), (pieces_of(700), 2)] {
            check(MidiFile::open_and_parse_with(&path, 127, sizes, threads, &Progress::default()), &format!("file, {sizes:?}"));
            check(load(short, sizes, HOT_MAX, threads), &format!("stream looked at for copies, {sizes:?}"));
            check(load(short, sizes, 0, threads), &format!("stream, {sizes:?}"));
            check(load_midz(short, 1500, 2, sizes, threads), &format!("midz, {sizes:?}"));
        }
    }
    let _ = std::fs::remove_file(&path);
    assert!(cut_tracks > 30);
    // Nothing to load is still an error.
    assert_eq!(load(&file_of(&[&[0, 0x90, 60, 1]])[..14], SIZES, HOT_MAX, 1).err().unwrap().0, "Truncated MIDI file");
}

/// A stream that breaks (a damaged archive) ends there, and says why.
#[test]
fn a_stream_that_breaks_loads_what_came_before() {
    let track = [1, 0x90, 60, 100, 1, 0x80, 60, 0].repeat(5000);
    let file = file_of(&[&track[..]; 3]);
    struct Broken<'a>(&'a [u8]);
    impl Read for Broken<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() { return Err(std::io::Error::other("bad checksum")) }
            self.0.read(buf)
        }
    }
    let at = 14 + 40_008 + 8 + 20_000;
    for hot_max in [HOT_MAX, 0] {
        let read = |to: usize| MidiFile::parse_stream_with(Plain(Broken(&file[..to])), 127, pieces_of(3000), hot_max, 1 << 20, 3, &Progress::default());
        let m = read(at).unwrap();
        assert_eq!((m.note_count, m.damage.as_deref()), (7500, Some("1 track cut short, 1 of 3 tracks missing (bad checksum)")));
        assert_eq!(read(file.len()).unwrap().damage.as_deref(), Some("bad checksum"));
        assert_eq!(read(14).err().unwrap().0, "bad checksum");
    }
    // The archive itself is what's broken: its first blocks are good.
    let mut packed = Vec::new();
    let tracks: Vec<Vec<u8>> = (0..6u8).map(|t| (0..20_000u32).flat_map(|i| [1, 0x90, (i * i % 97) as u8 + t, 1 + (i % 89) as u8, 1, 0x80, (i * i % 97) as u8 + t, 0]).collect()).collect();
    let file = file_of(&tracks.iter().map(|t| &t[..]).collect::<Vec<_>>());
    midz::pack(vec![("a.mid".into(), Box::new(&file[..]) as Box<dyn Read>)], &mut packed, 50_000, 4, true, &|_| ()).unwrap();
    for sizes in [SIZES, pieces_of(20_000), pieces_of(100)] {
        for keep in [packed.len() / 3, packed.len() / 2, packed.len() - 1] {
            let (mut r, index) = midz::Reader::unique(std::io::Cursor::new(packed[..keep].to_vec()), 0, 2).unwrap();
            let head = r.unit().unwrap().unwrap().to_vec();
            let m = MidiFile::parse_midz_with(&head, r, &index, packed.len() as u64, 127, sizes, 3, &Progress::default()).unwrap();
            assert!(m.note_count > 10_000 && m.note_count < 120_000, "{} notes", m.note_count);
            assert_eq!(m.tracks.len(), m.source_tracks);
            assert!(m.damage.is_some());
        }
    }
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

/// A byte that is no event ends its track, giant or not, and the tracks behind it are all there.
#[test]
fn a_damaged_giant_track_ends_where_the_damage_is() {
    let good = [0, 0x90, 60, 100].repeat(20_000);
    let giant = [&good[..], &[5, 0xF5, 1, 2], &good].concat();
    let small = [0, 0x90, 60, 100, 9, 60, 0];
    let mut file = file_of(&[&small, &giant, &small, &giant, &small]);
    for sizes in [SIZES, pieces_of(5000)] {
        for hot_max in [HOT_MAX, 1000] {
            let m = load(&file, sizes, hot_max, 4).unwrap();
            assert_eq!((m.note_count, m.end_tick, m.damage.as_deref()), (40_003, 9, Some("2 tracks cut short")));
        }
        assert_eq!(load_midz(&file, 7000, 2, sizes, 4).unwrap().note_count, 40_003);
    }
    // What isn't a track ends the file.
    let at = file.len() - small.len() - 8;
    file[at] = b'X';
    let m = load(&file, pieces_of(5000), 1000, 4).unwrap();
    assert_eq!((m.note_count, m.damage.as_deref()), (40_002, Some("2 tracks cut short, 1 of 5 tracks missing")));
}

#[test]
fn cancelling_an_archive_says_so() {
    struct Counted<'a>(&'a [u8], &'a Progress, u64);
    impl Read for Counted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(buf)?;
            if self.1.bytes.load(Relaxed) >= self.2 {
                self.1.cancel();
            }
            self.1.add(n as u64)?;
            Ok(n)
        }
    }
    let giant = [1, 0x90, 60, 100, 1, 0x80, 60, 0].repeat(100_000);
    let file = file_of(&[&giant[..]; 4]);
    for at in (1..60).map(|i| i * file.len() as u64 / 60) {
        let progress = Progress::default();
        let r = MidiFile::parse_stream_with(Plain(Counted(&file, &progress, at)), 127, pieces_of(5000), 1000, 5000, 4, &progress);
        assert_eq!(r.err().unwrap().0, "Load cancelled", "after {at} bytes");
    }
}

/// Reading ahead of the threads that pack has one limit for all giant tracks together.
#[test]
fn giant_tracks_are_not_all_unpacked_at_once() {
    let giant = [1, 0x90, 60, 100, 1, 0x80, 60, 0].repeat(350 << 7);
    let file = file_of(&[&giant[..]; 8]);
    let (progress, mut most) = (Progress::default(), 0);
    let watched = Watched(&file, 0, |n| most = most.max(n.saturating_sub(progress.live_bytes.load(Relaxed) + progress.midi_bytes.load(Relaxed))));
    let m = MidiFile::parse_stream_with(Plain(watched), 127, pieces_of(5000), 1000, 1, 4, &progress).unwrap();
    assert_eq!(m.note_count, 8 * (350 << 7));
    // (three times what a piece may need, and what the threads have in their hands)
    assert!(most < 600 << 10, "{} KB of {}", most >> 10, file.len() >> 10);
}

#[test]
fn copies_of_earlier_tracks_are_packed_once_and_share_their_list() {
    // Tracks A B A C B A: copies apart from their originals, as in merged black MIDIs.
    let mut rng = Rng(42);
    let tracks = [500, 300, 700].map(|events| random_track(&mut rng, events));
    let order = [0, 1, 0, 2, 1, 0];
    let file = file_of(&order.map(|t: usize| &tracks[t].0[..]));
    let progress = Progress::default();
    let m = MidiFile::parse_stream(Plain(&file[..]), 127, &progress).unwrap();
    assert_eq!(m.tracks.len(), order.len());
    for (i, &t) in order.iter().enumerate() {
        same(&decode(&m, i), &tracks[t].1.records, &format!("track {i}"));
    }
    assert!(Arc::ptr_eq(&m.tracks[0], &m.tracks[2]) && Arc::ptr_eq(&m.tracks[0], &m.tracks[5]));
    assert!(Arc::ptr_eq(&m.tracks[1], &m.tracks[4]) && !Arc::ptr_eq(&m.tracks[0], &m.tracks[1]));
    let notes: u64 = order.iter().map(|&t| notes_in(&tracks[t].1.records)).sum();
    assert_eq!((m.note_count, m.file_bytes, m.note_tracks), (notes, file.len() as u64, 6));
    assert_eq!(m.track_origin, [0, 1, 2, 3, 4, 5]);
}

#[test]
fn a_track_starting_like_another_is_still_packed_as_itself() {
    // Same length and the same bytes up to the last note: no copy, so packed as itself.
    let body = |last_key: u8| [&[0, 0x90, 60, 64, 1, 0x80, 60, 0].repeat(20_000)[..], &[0, 0x90, last_key, 64, 1, 0x80, last_key, 0, 0, 0xFF, 0x2F, 0]].concat();
    let (a, b) = (body(61), body(62));
    let m = load(&file_of(&[&a, &b, &a]), SIZES, HOT_MAX, 2).unwrap();
    let last_key = |i: usize| decode(&m, i).iter().rev().find_map(|(_, r)| match r { Record::Note { key, .. } => Some(*key), _ => None });
    assert_eq!((last_key(0), last_key(1), last_key(2)), (Some(61), Some(62), Some(61)));
    assert!(Arc::ptr_eq(&m.tracks[0], &m.tracks[2]) && !Arc::ptr_eq(&m.tracks[0], &m.tracks[1]));
    assert_eq!(m.note_count, 3 * 20_001);
}

#[test]
fn tracks_are_read_past_the_headers_count() {
    let mut rng = Rng(7);
    let tracks = [50; 3].map(|events| random_track(&mut rng, events).0);
    let mut file = file_of(&[&tracks[0], &tracks[1], &tracks[2]]);
    file[11] = 1; // says 1 track
    let tracks_end = file.len() as u64;
    file.extend_from_slice(b"junk"); // ignored
    let m = load(&file, SIZES, HOT_MAX, 2).unwrap();
    assert_eq!((m.source_tracks, m.file_bytes, m.tracks.len()), (3, tracks_end, 3));
    let path = std::env::temp_dir().join(format!("fmp_sat_test_{}.mid", std::process::id()));
    std::fs::write(&path, &file).unwrap();
    let f = MidiFile::open_and_parse(&path, 127, &Progress::default()).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!((f.note_count, f.tracks.len()), (m.note_count, 3));
}

#[test]
fn smpte_division_is_a_fixed_speed() {
    let hdr = |d: [u8; 2]| *b"MThd\0\0\0\x06\0\x01\0\x02".iter().chain(&d).copied().collect::<Vec<u8>>().first_chunk::<14>().unwrap();
    // -1 fps, 255 ticks per frame: 255 ticks a second.
    assert_eq!(parse_header(&hdr([0xFF, 0xFF])).unwrap(), (2, 255));
    assert_eq!(smpte_tempo(&hdr([0xFF, 0xFF])), Some(1_000_000));
    assert_eq!(parse_header(&hdr([0xE7, 40])).unwrap(), (2, 25 * 40));
    assert!(parse_header(&hdr([0xE7, 0])).is_err());
    assert_eq!(smpte_tempo(&hdr([1, 0xE0])), None);
}

/// Load a file's bytes from a midz archive with blocks of `block` bytes, `unpackers` of them at a time.
fn load_midz(file: &[u8], block: usize, unpackers: usize, sizes: Sizes, threads: usize) -> Result<MidiFile, ParseError> {
    let mut packed = Vec::new();
    midz::pack(vec![("a.mid".into(), Box::new(file) as Box<dyn Read>)], &mut packed, block, 4, true, &|_| ()).unwrap();
    let size = packed.len() as u64;
    let (mut r, tracks) = midz::Reader::unique(std::io::Cursor::new(packed), 0, unpackers).unwrap();
    let head = r.unit().unwrap().unwrap().to_vec();
    let progress = Progress::default();
    let m = MidiFile::parse_midz_with(&head, r, &tracks, size, 127, sizes, threads, &progress)?;
    assert_eq!(progress.bytes.load(Relaxed), size);
    Ok(m)
}

#[test]
fn tracks_are_read_from_midz_blocks_however_they_are_cut() {
    let mut rng = Rng(99);
    let tracks = [400, 3, 900, 0].map(|events| random_track(&mut rng, events));
    let order = [0, 1, 2, 0, 3, 2, 1, 0];
    let raw: Vec<&[u8]> = order.iter().map(|&t| &tracks[t].0[..]).collect();
    let file = file_of(&raw);
    let want = load(&file, SIZES, HOT_MAX, 2).unwrap();
    // (Blocks of a few events: a piece of a track is in many of them, and all wait for each other.)
    for (block, unpackers) in [(64, 1), (64, 3), (1000, 1), (5000, 2), (1 << 20, 1)] {
        for (sizes, threads) in [(SIZES, 2), (pieces_of(50), 1), (pieces_of(50), 5), (pieces_of(3000), 3)] {
            let what = format!("blocks of {block}, {unpackers} at once, {sizes:?}, {threads} threads");
            let m = load_midz(&file, block, unpackers, sizes, threads).unwrap();
            for (i, &t) in order.iter().enumerate() {
                same(&decode(&m, i), &tracks[t].1.records, &format!("track {i}, {what}"));
            }
            assert_eq!((m.note_count, m.file_bytes, m.end_tick, m.note_tracks), (want.note_count, want.file_bytes, want.end_tick, want.note_tracks), "{what}");
            assert_eq!((&m.tempos, &m.track_origin, &m.track_copies, m.source_tracks), (&want.tempos, &want.track_origin, &want.track_copies, want.source_tracks), "{what}");
        }
    }
}

/// A midz can say anything about its tracks, with checksums that fit: that ends in an error or in some song.
#[test]
fn a_midz_whose_index_is_nonsense_does_no_harm() {
    for round in 0..std::env::var("FUZZ").map_or(12, |n| n.parse().unwrap()) {
        let mut rng = Rng(round * 2 + 1);
        let tracks: Vec<_> = (0..4).map(|_| { let n = rng.below(600) as usize; random_track(&mut rng, n).0 }).collect();
        let raw: Vec<&[u8]> = (0..rng.below(8)).map(|_| &tracks[rng.below(4) as usize][..]).collect();
        let file = file_of(&raw);
        let mut arc = Vec::new();
        midz::pack(vec![("a.mid".into(), Box::new(&file[..]) as Box<dyn Read>)], &mut arc, 1500, 2, true, &|_| ()).unwrap();
        let good = midz::Index::read(&mut &arc[..]).unwrap();
        let blocks = arc[arc.len() - good.blocks.iter().map(|b| b.1).sum::<usize>()..].to_vec();
        for _ in 0..30 {
            let mut ix = good.clone();
            for _ in 0..1 + rng.below(3) {
                let (u, v) = (rng.below(ix.units.len() as u64) as usize, rng.below(ix.units.len() as u64) as u32);
                let list = &mut ix.files[0].1;
                let i = rng.below(list.len() as u64) as usize;
                match rng.below(6) {
                    0 => ix.units[u].cont ^= true,
                    1 => ix.units[u].len = [0, 1, 7, 8, 13, 14, 22, 5000][rng.below(8) as usize],
                    2 => list[i] = v,
                    3 => list.insert(i, v),
                    4 => { list.remove(i); if list.is_empty() { list.push(v) } }
                    _ => list.swap(0, i),
                }
            }
            let arc = [&ix.write().unwrap()[..], &blocks].concat();
            for sizes in [super::pieces::MIDZ_SIZES, pieces_of(100)] {
                let Ok((mut r, tracks)) = midz::Reader::unique(std::io::Cursor::new(arc.clone()), 0, 1 + rng.below(3) as usize) else { continue };
                let Ok(Some(head)) = r.unit().map(|h| h.map(|h| h.to_vec())) else { continue };
                let _ = MidiFile::parse_midz_with(&head, r, &tracks, arc.len() as u64, 127, sizes, 3, &Progress::default());
            }
        }
    }
}

#[test]
fn a_long_sysex_over_a_cut_keeps_its_bytes() {
    let payload: Vec<u8> = (0..20_000u32).map(|i| (i * 7 + i / 128 & 127) as u8).collect();
    let mut raw = [0, 0x90, 60, 64, 1, 0x80, 60, 0].repeat(300);
    raw.extend([0, 0xF0]);
    put_vlv(&mut raw, payload.len() as u64);
    raw.extend(&payload);
    raw.extend([0, 0x90, 60, 64, 1, 0x80, 60, 0].repeat(3000));
    let file = file_of(&[&raw]);
    let check = |m: MidiFile, what: &str| {
        let (at, len) = m.track(0).records().find_map(|(_, r)| match r { Record::Sysex { at, len, .. } => Some((at, len)), _ => None }).unwrap();
        assert!(m.sysex(at, len) == payload, "{what}");
        assert_eq!(m.note_count, 3300);
    };
    for piece in [2000, 2500, 5000] {
        for block in [3000, 1 << 20] {
            check(load_midz(&file, block, 2, pieces_of(piece), 3).unwrap(), &format!("midz, {piece}, blocks of {block}"));
        }
        check(load(&file, pieces_of(piece), 0, 3).unwrap(), &format!("stream, {piece}"));
    }
}

/// Tracks of a few passages again and again, notes held over their edges, with something else between them.
/// Taken over or packed again (as big tracks are), they give the same.
#[test]
fn passages_that_come_again_are_taken_over_exactly() {
    let mut rng = Rng(0x5EED_CAFE);
    let mut passage = |events: u64, held_long: bool| {
        let (mut raw, mut status) = (vec![], 0);
        for i in 0..events {
            let delta = match rng.below(400) { 0 => rng.below(200_000), 1..=150 => 0, _ => rng.below(9) };
            // (a zero, written the long way)
            if delta == 0 && rng.below(20) == 0 { raw.extend([0x80, 0]) } else { put_vlv(&mut raw, delta) }
            let (ch, key) = (rng.below(3) as u8, 60 + rng.below(6) as u8);
            let (new, data) = match rng.below(100) {
                0..=39 => (0x90 | ch, vec![key, 1 + rng.below(127) as u8]),
                40..=80 => (0x80 | ch, vec![key, 64]),
                81..=95 => (0x90 | ch, vec![key, 0]),
                96 | 97 => (0xB0 | ch, vec![7, rng.below(128) as u8]),
                98 => (0xFF, vec![0x51, 3, 7, rng.below(256) as u8, 0]),
                _ => (0xF0, [vec![9], vec![0x55; 9]].concat()),
            };
            if new != status || i == 0 || rng.below(2) == 0 { raw.push(new) }
            status = if new < 0xF0 { new } else { 0 };
            raw.extend(data);
        }
        if held_long { raw.extend([1, 0x90, 40, 1]) }
        raw
    };
    let (mut notes, mut again) = (0, 0);
    for round in 0..12 {
        let pool: Vec<_> = (0..3).map(|i| passage(20_000, i == round % 5)).collect();
        let tracks: Vec<Vec<u8>> = (0..4).map(|_| {
            let mut raw = vec![];
            for _ in 0..6 {
                raw.extend(passage(30, false));
                let one = &pool[passage(1, false).len() % 3];
                raw.extend(one);
                raw.extend(one);
            }
            raw.extend([0, 0xFF, 0x2F, 0]);
            raw
        }).collect();
        let file = file_of(&tracks.iter().map(|t| &t[..]).collect::<Vec<_>>());
        let (taken, packed) = (load(&file, SIZES, HOT_MAX, 1 + round % 4).unwrap(), load(&file, pieces_of(100_000), HOT_MAX, 4).unwrap());
        assert_eq!((taken.note_count, taken.end_tick, taken.channels_used), (packed.note_count, packed.end_tick, packed.channels_used));
        assert_eq!(format!("{:?}", taken.tempos), format!("{:?}", packed.tempos));
        for i in 0..tracks.len() {
            same(&decode(&taken, i), &decode(&packed, i), &format!("round {round}, track {i}"));
        }
        let dedup = Dedup::new();
        let mut pairer = pair::Pairer::new(&dedup, 127);
        for t in &tracks {
            pairer.track(&[&t[..], &[0; 64]].concat(), t.len());
            (notes, again) = (notes + pairer.found().0, again + pairer.taken);
        }
    }
    println!("{again} of {notes} notes taken over");
    assert!(again * 4 > notes, "{again} of {notes} notes taken over");
}

/// The same bytes are other notes after another status byte, and another wait after a longer rest.
#[test]
fn what_came_before_a_passage_matters() {
    // It begins with a note that has no status byte, where a mark will be.
    let start = (1..128u8).map(|vel| [3, 60, vel, 1, 0x80, 60, 0, 0, 0x81, 60, 0]).find(|s| repeats::marks(u64::from_le_bytes(s[..8].try_into().unwrap()))).unwrap();
    let mut passage = start.to_vec();
    for i in 0..5000u32 {
        passage.extend([1, 0x92, (i * i % 97) as u8, 1 + (i % 50) as u8, 2, 0x82, (i * i % 97) as u8, 0]);
    }
    // (no mark where no time passes)
    let tracks: Vec<Vec<u8>> = [(0x90, 0), (0x91, 0), (0x90, 5), (0x91, 5), (0x90, 0)].iter().enumerate().map(|(i, &(status, rest))| {
        let before = [&[0, 0xB0, 7, i as u8, rest, 0x80, 1, 0][..], &[0, status, 1, 0].repeat(repeats::APART)].concat();
        [&before[..], &passage, &[0, 0xFF, 0x2F, 0]].concat()
    }).collect();
    let file = file_of(&tracks.iter().map(|t| &t[..]).collect::<Vec<_>>());
    let (taken, packed) = (load(&file, SIZES, HOT_MAX, 1).unwrap(), load(&file, pieces_of(9000), HOT_MAX, 1).unwrap());
    for i in 0..tracks.len() {
        same(&decode(&taken, i), &decode(&packed, i), &format!("track {i}"));
    }
}
