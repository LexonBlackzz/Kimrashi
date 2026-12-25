//! Tempo changes and the times of ticks from them. Some songs change their tempo at every other
//! tick, tens of millions of times, so the changes are stored small.

use crate::parser::{get_vlv, put_vlv, MidiFile};
use std::sync::Arc;

/// Changes from one mark to the next.
const EVERY: usize = 64;

/// The tempo until the first change (120 BPM).
const FIRST: u32 = 500_000;

/// Tempo changes in the order of their ticks; of several at a tick, the last counts. Each is its
/// distance from the one before and the difference of the tempos, both as short numbers (2 or 3
/// bytes mostly). Every `EVERY`th is a mark instead, which reading can start from.
#[derive(Clone, Debug, PartialEq)]
pub struct Tempos {
    bytes: Vec<u8>,
    marks: Vec<Mark>,
    len: usize,
    /// The last change, the tempo before it, and where in `bytes` their difference is.
    last: Mark,
    before: u32,
    at: usize,
    /// How many changes the file has, and whether the first (at tick 0) is one of them.
    events: u64,
    first: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Mark {
    tick: u64,
    /// Its time in units of 1/division µs. A tick is a whole number of them at any tempo, so
    /// nothing is rounded and millions of changes less than a microsecond apart still add up.
    start: u64,
    /// Where the change after it is in `bytes`, and its tempo in the lower 24 bits.
    at_us: u64,
}

impl Mark {
    fn us(&self) -> u32 { self.at_us as u32 & 0xFF_FFFF }
    fn at(&self) -> usize { (self.at_us >> 24) as usize }
}

/// The time of `tick` at a tempo that began at `from` (they last for centuries, then saturate).
#[inline]
fn time(from: u64, start: u64, us: u32, tick: u64) -> u64 {
    start.saturating_add((tick - from).saturating_mul(us as u64))
}

/// A tempo and the ticks it lasts, as last looked up: its neighbours are quick to find from it.
#[derive(Clone, Copy, Debug, Default)]
pub struct TempoHint {
    tick: u64,
    /// The tick of the next change (none: the last there is), and where the rest of it is. (0
    /// if nothing was looked up yet.)
    next: u64,
    at: usize,
    start: u64,
    us: u32,
    /// The mark it was read from.
    mark: u32,
}

impl Default for Tempos {
    fn default() -> Self {
        let first = Mark { tick: 0, start: 0, at_us: FIRST as u64 };
        Self { bytes: Vec::new(), marks: vec![first], len: 1, last: first, before: FIRST, at: 0, events: 0, first: false }
    }
}

impl Tempos {
    /// A change to `us` microseconds a quarter, not before the last one.
    pub fn push(&mut self, tick: u64, us: u32) {
        // (0 would divide by zero in `time_to_tick`; a file's tempo has 24 bits)
        let us = us.clamp(1, 0xFF_FFFF);
        self.events += 1;
        self.first |= tick == 0;
        let marked = |len: usize| len % EVERY == 1;
        if tick <= self.last.tick {
            if marked(self.len) {
                self.marks.last_mut().unwrap().at_us = (self.bytes.len() as u64) << 24 | us as u64;
            } else {
                self.bytes.truncate(self.at);
                self.put_difference(self.before, us);
            }
            self.last.at_us = us as u64;
            return;
        }
        let Mark { tick: from, start, .. } = self.last;
        self.before = self.last.us();
        self.last = Mark { tick, start: time(from, start, self.before, tick), at_us: us as u64 };
        self.len += 1;
        if marked(self.len) {
            self.marks.push(Mark { at_us: (self.bytes.len() as u64) << 24 | us as u64, ..self.last });
        } else {
            put_vlv(&mut self.bytes, tick - from);
            self.at = self.bytes.len();
            self.put_difference(self.before, us);
        }
    }

    fn put_difference(&mut self, from: u32, to: u32) {
        let d = to as i32 - from as i32;
        put_vlv(&mut self.bytes, ((d << 1) ^ (d >> 31)) as u32 as u64);
    }

    /// The changes of several tracks as one list (at the same tick, the last track's counts).
    pub fn merged(mut tracks: Vec<Tempos>) -> Self {
        tracks.retain(|t| t.events > 0);
        let mut all = if tracks.len() < 2 {
            tracks.pop().unwrap_or_default()
        } else {
            // ponytail: 16 bytes for each change while sorting; merge the lists if a song with
            // millions of them on several tracks turns up.
            let mut changes: Vec<(u64, u32)> = tracks.iter().flat_map(|t| t.iter()).collect();
            changes.sort_by_key(|c| c.0); // (stable)
            Self { events: tracks.iter().map(|t| t.events).sum(), ..changes.into_iter().collect() }
        };
        all.bytes.shrink_to_fit();
        all.marks.shrink_to_fit();
        all
    }

    /// How many tempo changes the file has (those replaced at the same tick included).
    pub fn events(&self) -> u64 { self.events }

    /// Memory used.
    pub fn bytes(&self) -> usize { self.bytes.len() + self.marks.len() * std::mem::size_of::<Mark>() }

    /// (tick, microseconds a quarter) of each change.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        let (mut at, mut first) = (self.enter(0), self.first);
        std::iter::from_fn(move || {
            if !std::mem::take(&mut first) {
                if at.next == u64::MAX { return None; }
                self.step(&mut at);
            }
            Some((at.tick, at.us))
        })
    }

    fn enter(&self, mark: usize) -> TempoHint {
        let m = self.marks[mark];
        let mut h = TempoHint { tick: m.tick, start: m.start, us: m.us(), at: m.at(), mark: mark as u32, next: 0 };
        self.peek(&mut h);
        h
    }

    /// Where the changes from a mark on end in `bytes`, and the tick of the next mark.
    #[inline]
    fn end(&self, mark: usize) -> (usize, u64) {
        self.marks.get(mark + 1).map_or((self.bytes.len(), u64::MAX), |m| (m.at(), m.tick))
    }

    #[inline]
    fn peek(&self, h: &mut TempoHint) {
        let (end, tick) = self.end(h.mark as usize);
        h.next = tick;
        if h.at < end {
            let (wait, at) = get_vlv(&self.bytes, h.at);
            (h.next, h.at) = (h.tick + wait, at);
        }
    }

    /// On to the next change, which there is.
    #[inline]
    fn step(&self, h: &mut TempoHint) {
        if h.at >= self.end(h.mark as usize).0 {
            *h = self.enter(h.mark as usize + 1);
            return;
        }
        let (d, at) = get_vlv(&self.bytes, h.at);
        h.start = time(h.tick, h.start, h.us, h.next);
        h.us = h.us.wrapping_add((d as u32 >> 1) ^ (d as u32 & 1).wrapping_neg());
        (h.tick, h.at) = (h.next, at);
        self.peek(h);
    }

    /// Bring `h` to the tempo at `tick`.
    fn find(&self, tick: u64, h: &mut TempoHint) {
        let mark = h.mark as usize;
        if h.next == 0 || tick < h.tick || tick >= self.end(mark).1 {
            *h = self.enter(if h.next != 0 && tick >= h.tick && tick < self.end(mark + 1).1 {
                mark + 1
            } else {
                self.marks.partition_point(|m| m.tick <= tick) - 1
            });
        }
        while tick >= h.next && h.next != u64::MAX {
            self.step(h);
        }
    }

    /// The tempo at a time, in the units of `Mark::start`.
    fn find_time(&self, units: u64) -> TempoHint {
        let mut h = self.enter(self.marks.partition_point(|m| m.start <= units) - 1);
        while h.next != u64::MAX && time(h.tick, h.start, h.us, h.next) <= units {
            self.step(&mut h);
        }
        h
    }
}

impl FromIterator<(u64, u32)> for Tempos {
    fn from_iter<I: IntoIterator<Item = (u64, u32)>>(changes: I) -> Self {
        let mut all = Self::default();
        for (tick, us) in changes { all.push(tick, us); }
        all
    }
}

#[derive(Clone, Debug)]
pub struct TempoMap {
    tempos: Arc<Tempos>,
    division: u64,
    /// 2^64 / division, to divide by multiplying (see `us`).
    inverse: u64,
    duration_ticks: u64,
    duration_us: u64,
}

impl TempoMap {
    pub fn from_midi(midi: &MidiFile) -> Self {
        let division = midi.division as u64;
        let tempos = midi.tempos.clone();
        // 3 more seconds at the end of the song let trailing notes and reverb decay.
        const END_BUFFER_US: u64 = 3_000_000;
        let last = tempos.last;
        let end_tick = midi.end_tick.max(last.tick);
        Self {
            duration_ticks: end_tick + END_BUFFER_US * division / last.us() as u64,
            duration_us: time(last.tick, last.start, last.us(), end_tick) / division + END_BUFFER_US,
            inverse: u64::MAX / division,
            division,
            tempos,
        }
    }

    /// `units / division`. This runs for every note, and a 64-bit division is slow on older CPUs.
    /// Exact for the first 2^64 / division units (hours, even at the finest division), and at
    /// most a microsecond less after that.
    #[inline]
    fn us(&self, units: u64) -> u64 {
        ((units as u128 + 1) * self.inverse as u128 >> 64) as u64
    }

    /// `hint` is what was looked up last: the same tempo, or one near it, is quick to find.
    #[inline]
    pub fn tick_to_time_with_cache(&self, tick: u64, hint: &mut TempoHint) -> u64 {
        if tick < hint.tick || tick >= hint.next {
            self.tempos.find(tick, hint);
        }
        self.us(time(hint.tick, hint.start, hint.us, tick)).min(self.duration_us)
    }

    /// The last tick that is not after `time_us`.
    pub fn time_to_tick(&self, time_us: u64) -> u64 {
        if time_us >= self.duration_us {
            return self.duration_ticks;
        }
        let units = time_us.saturating_mul(self.division);
        let h = self.tempos.find_time(units);
        h.tick + (units - h.start) / h.us as u64
    }

    pub fn duration_us(&self) -> u64 {
        self.duration_us
    }

    /// Microseconds per tick at the tempo looked up last.
    pub fn us_per_tick(&self, hint: &TempoHint) -> f32 {
        hint.us as f32 / self.division as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random changes (some at the same tick, some far apart, some at tick 0) against the plain way:
    /// a list of (tick, time, tempo), searched from the start.
    #[test]
    fn small_tempo_changes_give_the_times_of_plain_ones() {
        let mut seed = 99u64;
        let mut rand = move |n: u64| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (seed >> 33) % n };
        for round in 0..60 {
            let changes = [0, 1, 2, 63, 64, 65, 129, 1000][round % 8];
            let (mut tick, mut tempos, mut plain) = (if round % 3 == 0 { 0 } else { 5 }, Tempos::default(), vec![(0u64, 0u64, FIRST)]);
            let mut file = vec![];
            for _ in 0..changes {
                let us = match rand(4) { 0 => 1 + rand(3) as u32, 1 => rand(0xFF_FFFF) as u32 + 1, _ => 400_000 + rand(100) as u32 };
                tempos.push(tick, us);
                file.push((tick, us));
                let &(t, start, u) = plain.last().unwrap();
                if t == tick { plain.last_mut().unwrap().2 = us } else { plain.push((tick, start + (tick - t) * u as u64, us)) }
                tick += [0, 1, rand(200), rand(100_000)][rand(4) as usize];
            }
            assert_eq!(tempos.events(), changes as u64);
            let mut last_of_each = file.clone();
            last_of_each.reverse();
            last_of_each.dedup_by_key(|c| c.0);
            last_of_each.reverse();
            assert_eq!(tempos.iter().collect::<Vec<_>>(), last_of_each, "round {round}");
            // the same split over three tracks (each tick's changes on one of them)
            let mut tracks = vec![Tempos::default(); 3];
            for &(t, us) in &file { tracks[t as usize % 3].push(t, us); }
            assert_eq!(Tempos::merged(tracks), tempos, "round {round}");

            let end = plain.last().unwrap().0 + 1000;
            let midi = MidiFile { tempos: Arc::new(tempos), end_tick: end, division: 96, ..MidiFile::default() };
            let map = TempoMap::from_midi(&midi);
            let at = |tick: u64| { let &(t, start, us) = plain.iter().rfind(|p| p.0 <= tick).unwrap(); (start + (tick - t) * us as u64, us) };
            let (mut hint, mut near) = (TempoHint::default(), 0);
            for i in 0..3000 {
                // on by a little, back by a little, or anywhere
                near = match i % 7 { 0 => rand(end), 1 | 2 => near.saturating_sub(rand(300)), _ => (near + rand(300)).min(end) };
                let (units, us) = at(near);
                assert_eq!(map.tick_to_time_with_cache(near, &mut hint), units / 96, "round {round} tick {near}");
                assert_eq!(map.us_per_tick(&hint), us as f32 / 96.0);
                let t = units / 96;
                let want = (0..).map(|d| near + d).take_while(|&n| at(n).0 <= t * 96).last().unwrap_or_else(|| (0..=near).rev().find(|&n| at(n).0 <= t * 96).unwrap());
                assert_eq!(map.time_to_tick(t), want, "round {round} time {t}");
            }
        }
    }

    #[test]
    fn on_the_same_tick_the_last_track_counts() {
        let tracks = [vec![(0, 300_000), (10, 7)], vec![(10, 8), (10, 9)], vec![(4, FIRST)]];
        let all = Tempos::merged(tracks.iter().map(|t| t.iter().copied().collect()).collect());
        assert_eq!(all.iter().collect::<Vec<_>>(), [(0, 300_000), (4, FIRST), (10, 9)]);
        assert_eq!(all.events(), 5);
    }
}
