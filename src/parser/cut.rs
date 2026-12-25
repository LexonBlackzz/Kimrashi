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
use std::collections::VecDeque;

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
    /// Earlier cuts that notes may still be held from: `queued` and `opens` there.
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
        self.earlier.push_back((self.queued, self.opens.clone()));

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
    waiting: Vec<Pending>,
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
    let waiting: Vec<Pending> = seq.queue.iter().copied().collect();
    let open = (0..).zip(&waiting).filter(|(_, p)| p.is_open()).map(|(i, _)| i).collect();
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
        t.tempos.append(&mut piece.tempos);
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
        (decode(&m, 0), m.tempos.clone(), m.end_tick, m.note_count, other.0, other.1, other.2)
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
}
