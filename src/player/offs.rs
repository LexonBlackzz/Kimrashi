//! The note-offs that are due, in a ring with a slot per tick.
//!
//! A black MIDI can have a new tick on almost every note. Finding the next note-off is then
//! most of the work, and in the ring it is looking for the next set bit. Note-offs further
//! away than the ring reaches wait in a `RadixHeap` and move in as it advances.

use super::*;

/// Ticks the ring reaches ahead.
pub(super) const RING: usize = 1 << 14;
const NONE: u32 = u32::MAX;

/// One entry: a note-off (channel, key), or those of this many runs from this one on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Off {
    Key(u8, u8),
    Run(u32, u8),
}

/// Bulk runs one `Off::Run` stands for at most. DYHTM lets go of 100 M notes at one tick: an
/// entry for each of their runs took 60 ms to move when the tick came.
pub(super) const RUNS_MOST: u8 = 64;

/// The notes of a run share their channel and end tick, so the note-offs of those sent take
/// one entry instead of one each, and runs that follow one another and end together share it
/// too. It stands where theirs would have, so they come out in the same order.
#[derive(Clone, Copy)]
pub(super) struct OffRun {
    pub ch: u8,
    pub n: u8,
    pub keys: [u8; 16],
}

#[cfg(test)]
thread_local! {
    /// Tests: give every note-off its own entry, as before runs shared one.
    pub(super) static NO_RUN_GROUPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Copy)]
struct Node {
    off: Off,
    next: u32,
}

pub(super) struct Offs {
    /// The first and last entry of each tick from `at` to `horizon`, in `pool`, and a bit for
    /// each that has any.
    slots: Box<[(u32, u32)]>,
    bits: Box<[u64]>,
    pool: Vec<Node>,
    /// The first free place in `pool`; each names the next.
    free: u32,
    /// Entries in the ring.
    near: usize,
    /// Those at `horizon` and after. Looked at with `min_key_below` only: `min_key` would move
    /// it past ticks that can still get note-offs.
    far: RadixHeap<Off>,
    /// The first tick in `far`, u64::MAX if it is empty: mostly there is no need to look there.
    far_next: u64,
    /// The tick the ring stands at, and the first one it does not reach.
    at: u64,
    horizon: u64,
    /// What `Off::Run`s stand for, and the free places in it.
    runs: Vec<OffRun>,
    free_runs: Vec<u32>,
    /// Scratch: a tick's entries on their way in from `far`.
    buf: Vec<Off>,
}

impl Offs {
    pub(super) fn new() -> Self {
        Self {
            slots: vec![(NONE, NONE); RING].into(),
            bits: vec![0; RING / 64].into(),
            pool: Vec::new(),
            free: NONE,
            near: 0,
            far: RadixHeap::new(),
            far_next: u64::MAX,
            at: 0,
            horizon: RING as u64,
            runs: Vec::new(),
            free_runs: Vec::new(),
            buf: Vec::new(),
        }
    }

    #[inline]
    fn slot(tick: u64) -> usize {
        tick as usize & (RING - 1)
    }

    /// Add an entry at the end of its tick's.
    #[inline]
    fn put(&mut self, tick: u64, off: Off) {
        let node = Node { off, next: NONE };
        let n = match self.free {
            NONE => {
                self.pool.push(node);
                self.pool.len() as u32 - 1
            }
            n => {
                self.free = std::mem::replace(&mut self.pool[n as usize], node).next;
                n
            }
        };
        let i = Self::slot(tick);
        let slot = &mut self.slots[i];
        if slot.0 == NONE {
            *slot = (n, n);
            self.bits[i / 64] |= 1 << (i % 64);
        } else {
            self.pool[slot.1 as usize].next = n;
            slot.1 = n;
        }
        self.near += 1;
    }

    #[inline]
    fn push_entry(&mut self, tick: u64, off: Off) {
        debug_assert!(tick >= self.at, "a note-off before the tick being played");
        if tick < self.horizon {
            self.put(tick, off);
        } else {
            self.far.push(tick, off);
            self.far_next = self.far_next.min(tick);
        }
    }

    /// Add a note-off at `tick`, which is never before the tick the ring stands at.
    #[inline]
    pub(super) fn push(&mut self, tick: u64, ch: u8, key: u8) {
        self.push_entry(tick, Off::Key(ch, key));
    }

    /// `push` for each key of a run.
    #[inline]
    pub(super) fn push_run(&mut self, tick: u64, run: OffRun) {
        #[cfg(test)]
        let one_each = NO_RUN_GROUPS.with(|g| g.get());
        #[cfg(not(test))]
        let one_each = false;
        if run.n < 2 || one_each {
            for &key in &run.keys[..run.n as usize] {
                self.push(tick, run.ch, key);
            }
            return;
        }
        let i = match self.free_runs.pop() {
            Some(i) => {
                self.runs[i as usize] = run;
                i
            }
            None => {
                self.runs.push(run);
                self.runs.len() as u32 - 1
            }
        };
        let last = if tick < self.horizon {
            match self.slots[Self::slot(tick)].1 {
                NONE => None,
                n => Some(&mut self.pool[n as usize].off),
            }
        } else {
            self.far.last_at(tick)
        };
        match last {
            Some(Off::Run(from, n)) if *from + *n as u32 == i && *n < RUNS_MOST => *n += 1,
            _ => self.push_entry(tick, Off::Run(i, 1)),
        }
    }

    /// Stand at `tick`, and let in what the ring now reaches. (The slots it goes to are empty:
    /// they were out of reach until now, so what is added after it comes after it.)
    #[inline]
    fn move_to(&mut self, tick: u64) {
        self.at = tick;
        if self.horizon.saturating_sub(tick) <= RING as u64 / 2 {
            self.advance();
        }
    }

    #[cold]
    fn advance(&mut self) {
        self.horizon = self.at.saturating_add(RING as u64);
        if self.far_next >= self.horizon {
            return;
        }
        let mut buf = std::mem::take(&mut self.buf);
        while let Some(tick) = self.far.min_key_below(self.horizon) {
            self.far.take_min(&mut buf);
            for off in buf.drain(..) {
                self.put(tick, off);
            }
        }
        self.buf = buf;
        self.far_next = self.far.peek_min().unwrap_or(u64::MAX);
    }

    /// The first tick below `limit` that has note-offs; the ring then stands there. If there
    /// is none it stands at `limit`, or stays if that is u64::MAX (the end of the song).
    #[inline]
    pub(super) fn next_below(&mut self, limit: u64) -> Option<u64> {
        if self.near == 0 {
            let found = (self.far_next < limit).then_some(self.far_next);
            if found.is_some() || limit != u64::MAX {
                self.move_to(found.unwrap_or(limit));
            }
            return found;
        }
        // Some slot from here to the horizon has its bit set.
        let mut tick = self.at;
        while tick < limit {
            let i = Self::slot(tick);
            let bits = self.bits[i / 64] >> (i % 64);
            if bits != 0 {
                tick += bits.trailing_zeros() as u64;
                break;
            }
            tick = (tick | 63) + 1;
        }
        self.move_to(tick.min(limit));
        (tick < limit).then_some(tick)
    }

    /// Whether any are left at the tick the ring stands at.
    #[inline]
    pub(super) fn any(&self) -> bool {
        self.slots[Self::slot(self.at)].0 != NONE
    }

    /// Take the first entry at the tick the ring stands at.
    #[inline]
    pub(super) fn pop(&mut self) -> Option<Off> {
        let i = Self::slot(self.at);
        let n = self.slots[i].0;
        if n == NONE {
            return None;
        }
        let node = &mut self.pool[n as usize];
        let (off, next) = (node.off, std::mem::replace(&mut node.next, self.free));
        self.free = n;
        self.slots[i].0 = next;
        if next == NONE {
            self.slots[i].1 = NONE;
            self.bits[i / 64] &= !(1 << (i % 64));
        }
        self.near -= 1;
        Some(off)
    }

    #[inline]
    pub(super) fn run(&self, i: u32) -> OffRun {
        self.runs[i as usize]
    }

    /// The runs of an `Off::Run` have been played.
    #[inline]
    pub(super) fn free(&mut self, from: u32, n: u8) {
        // The first on top, so that they are taken again in order.
        self.free_runs.extend((from..from + n as u32).rev());
    }

    /// Entries, one for all the runs that share it.
    pub(super) fn len(&self) -> usize {
        self.near + self.far.len()
    }

    /// Note-offs, at most: a run is counted as 16 (it holds up to that many).
    pub(super) fn pending(&self) -> usize {
        self.len() + 16 * (self.runs.len() - self.free_runs.len())
    }

    /// Every note-off as (tick, channel, key), in no order.
    pub(super) fn keys(&self) -> impl Iterator<Item = (u64, u8, u8)> + '_ {
        let near = self.slots.iter().enumerate().flat_map(move |(i, &(first, _))| {
            let tick = self.at + ((i as u64).wrapping_sub(self.at) & (RING as u64 - 1));
            let mut n = first;
            std::iter::from_fn(move || {
                let node = self.pool.get(n as usize)?;
                n = node.next;
                Some((tick, node.off))
            })
        });
        near.chain(self.far.items()).flat_map(move |(tick, off)| {
            let (one, runs) = match off {
                Off::Key(ch, key) => (Some((ch, key)), 0..0),
                Off::Run(from, n) => (None, from..from + n as u32),
            };
            let of_runs = runs.flat_map(move |i| {
                let run = self.run(i);
                (0..run.n as usize).map(move |k| (run.ch, run.keys[k]))
            });
            one.into_iter().chain(of_runs).map(move |(ch, key)| (tick, ch, key))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// The keys of everything due at the tick the ring stands at, in order.
    fn take(offs: &mut Offs) -> Vec<(u8, u8)> {
        let mut got = vec![];
        while let Some(off) = offs.pop() {
            match off {
                Off::Key(ch, key) => got.push((ch, key)),
                Off::Run(from, n) => {
                    for i in from..from + n as u32 {
                        let run = offs.run(i);
                        got.extend(run.keys[..run.n as usize].iter().map(|&key| (run.ch, key)));
                    }
                    offs.free(from, n);
                }
            }
        }
        got
    }

    #[test]
    fn the_ring_gives_note_offs_in_the_order_they_were_added() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for start in [0, (1 << 32) - 500, 3 << 32] {
            let mut offs = Offs::new();
            let mut model = BTreeMap::<u64, Vec<(u8, u8)>>::new();
            let (mut now, mut id) = (start, 0u32);
            assert_eq!(offs.next_below(now), None);
            for _ in 0..3_000 {
                for _ in 0..rnd(5) {
                    let tick = now + [0, 1, 50, 16_383, 16_384, 16_385, 1 << 20, 1 << 33][rnd(8) as usize];
                    let mut keys = [0u8; 16];
                    let n = if rnd(2) == 0 { 1 } else { 2 + rnd(15) as usize };
                    for key in &mut keys[..n] {
                        (*key, id) = (id as u8, id + 1);
                    }
                    let ch = (id >> 8) as u8 & 15;
                    if n == 1 {
                        offs.push(tick, ch, keys[0]);
                    } else {
                        offs.push_run(tick, OffRun { ch, n: n as u8, keys });
                    }
                    model.entry(tick).or_default().extend(keys[..n].iter().map(|&key| (ch, key)));
                }
                let reach = if rnd(3) == 0 { 40_000 } else { 60 };
                let limit = now + rnd(reach);
                let found = offs.next_below(limit);
                assert_eq!(found, model.first_key_value().map(|(&t, _)| t).filter(|&t| t < limit), "below {limit}");
                now = found.unwrap_or(limit);
                assert_eq!(take(&mut offs), model.remove(&now).unwrap_or_default(), "at {now}");
                assert_eq!(offs.keys().count(), model.values().map(Vec::len).sum::<usize>());
            }
            // Every one with its tick, and then the rest of them to the end.
            let (mut all, mut want): (Vec<_>, Vec<_>) = (offs.keys().collect(), vec![]);
            want.extend(model.iter().flat_map(|(&t, keys)| keys.iter().map(move |&(ch, key)| (t, ch, key))));
            all.sort();
            want.sort();
            assert_eq!(all, want);
            while let Some(tick) = offs.next_below(u64::MAX) {
                assert_eq!(Some((tick, take(&mut offs))), model.pop_first());
            }
            assert!(model.is_empty() && offs.len() == 0 && offs.pending() == 0);
        }
    }

    /// (Walking there would not finish.)
    #[test]
    fn a_long_silence_is_jumped_over() {
        let mut offs = Offs::new();
        offs.push(5, 1, 60);
        offs.push(1 << 40, 2, 61);
        assert_eq!((offs.next_below(u64::MAX), offs.pop(), offs.pop()), (Some(5), Some(Off::Key(1, 60)), None));
        assert_eq!((offs.next_below(1 << 40), offs.pop()), (None, Some(Off::Key(2, 61))));
        assert_eq!(offs.next_below(u64::MAX), None);
        offs.push(1 << 41, 3, 62);
        assert_eq!((offs.next_below(u64::MAX), offs.pop()), (Some(1 << 41), Some(Off::Key(3, 62))));
        assert_eq!(offs.next_below(u64::MAX), None);
        // Nothing left: it stayed where it was, and notes can go on from there.
        offs.push((1 << 41) + 1, 3, 63);
        assert_eq!(offs.next_below(u64::MAX), Some((1 << 41) + 1));
    }

    #[test]
    fn the_ring_is_small() {
        let offs = Offs::new();
        assert_eq!(std::mem::size_of::<Node>(), 12);
        assert_eq!(std::mem::size_of_val(&offs.slots[..]) + std::mem::size_of_val(&offs.bits[..]), 133_120);
    }
}
