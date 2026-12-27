//! Long passages of a track that were packed before, here or in another track, aren't packed again.
//!
//! While a track is packed, places are marked every few kilobytes, chosen by what is written there, so
//! the same passage has them in the same places wherever it is. A chunk ends at each. What was packed
//! between two marks is the same again if
//! - as many notes are held on each channel and key at the first mark,
//! - the bytes between them are the same,
//! - and so are those that follow, up to where every note that began before the second mark is released.
//!
//! Then its chunks are taken over, the notes held at the first mark get the releases they got last time,
//! and packing goes on at the second mark, where notes are held whose ends are known.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};

/// Marks are at least this many bytes apart.
pub(super) const APART: usize = 8 << 10;

/// Bytes behind a mark that it is found by.
pub(super) const SAMPLE: usize = APART;

/// Is an event that begins with these bytes a place to mark? One in four is.
#[inline(always)]
pub(super) fn marks(bytes: u64) -> bool {
    bytes.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 62 == 0
}

/// What a mark is found by: the bytes there, and all that matters of what was before.
pub(super) type Key = (u64, u64);

/// What the writer counted (see `Writer`), and how many notes began.
#[derive(Clone, Copy, Default)]
pub(super) struct Counted {
    pub notes: u64,
    pub written: u64,
    pub moments: u64,
    pub chords: u64,
    pub channels: u16,
    pub keys: [u128; 2],
}

/// `Mark::over` when it isn't known.
pub(super) const NEVER: usize = usize::MAX;

/// A mark, and what is between it and the next one.
#[derive(Clone)]
pub(super) struct Mark {
    pub key: Key,
    pub running: u8,
    /// How long ago the last event was that became a moment.
    pub since: u64,
    /// Ticks and bytes to the next mark, and what those bytes are. (0 bytes: that isn't known yet.)
    pub ticks: u64,
    pub len: usize,
    pub bytes: (u64, u64, usize),
    /// How many bytes from here on have the releases of all notes held here. (`NEVER`: not known, so nothing
    /// can go on from here.)
    pub over: usize,
    pub counted: Counted,
    /// Where in `Run::held`, `refs` and `tempos` its own are.
    pub held: Range<u32>,
    pub refs: Range<u32>,
    pub tempos: Range<u32>,
}

/// The marks of a track in order.
#[derive(Default)]
pub(super) struct Run {
    pub marks: Vec<Mark>,
    /// The notes held: channel and key, and in how many ticks from the mark each is released. The first on a channel and
    /// key is released first.
    pub held: Vec<(u16, u32)>,
    pub refs: Vec<u32>,
    /// Ticks from the mark on.
    pub tempos: Vec<(u64, u32)>,
}

pub(super) fn part<'a, T>(list: &'a [T], at: &Range<u32>) -> &'a [T] {
    &list[at.start as usize..at.end as usize]
}

/// Add `more` to `list`; where it is.
pub(super) fn put<T: Clone>(list: &mut Vec<T>, more: &[T]) -> Range<u32> {
    let from = list.len() as u32;
    list.extend_from_slice(more);
    from..list.len() as u32
}

impl Run {
    pub fn clear(&mut self) {
        self.marks.clear();
        self.held.clear();
        self.refs.clear();
        self.tempos.clear();
    }

    /// Add these marks of another one.
    pub fn take(&mut self, other: &Run, marks: Range<usize>) {
        for m in &other.marks[marks] {
            self.marks.push(Mark {
                held: put(&mut self.held, part(&other.held, &m.held)),
                refs: put(&mut self.refs, part(&other.refs, &m.refs)),
                tempos: put(&mut self.tempos, part(&other.tempos, &m.tempos)),
                ..m.clone()
            });
        }
    }

    /// How many bytes behind mark `from` are the same as `rest`, and the marks from where to where can be taken over.
    pub fn same(&self, from: usize, rest: &[u8]) -> (usize, Option<Range<usize>>) {
        if self.marks[from].over == NEVER {
            return (0, None);
        }
        let (mut same, mut at) = (from, 0);
        while let Some(m) = self.marks.get(same).filter(|m| m.len > 0 && at + m.len <= rest.len()) {
            if super::raw_key(&rest[at..at + m.len]) != m.bytes {
                break;
            }
            at += m.len;
            same += 1;
        }
        // (`left`: what is the same from `to` on)
        let (mut to, mut left) = (same, 0);
        while to > from && self.marks.get(to).is_none_or(|m| m.over > left) {
            to -= 1;
            left += self.marks[to].len;
        }
        (at, (to > from).then_some(from..to))
    }
}

/// Marks known, new ones and older ones. When there are many new ones, the older ones are forgotten.
type Shard = [HashMap<Key, (Arc<Run>, u32)>; 2];

const SHARDS: usize = 64;

/// New marks of a shard at most: 8,000 of each kind in all. (More don't make loading faster.)
const MOST: usize = 128;

/// Of a run that is only new in part, so many marks behind that are kept too. With none of them, what follows on the
/// new part would have to be packed again up to where the notes held have ended.
const BEHIND: usize = 8;

/// The passages packed lately, of tracks that are packed whole. (In pieces of giant ones too few would be
/// found: they would have to end within the piece, notes and all.)
pub(super) struct Repeats {
    shards: Vec<Mutex<Shard>>,
}

impl Repeats {
    pub fn new() -> Self {
        Repeats { shards: (0..SHARDS).map(|_| Mutex::default()).collect() }
    }

    fn shard(&self, key: &Key) -> std::sync::MutexGuard<'_, Shard> {
        self.shards[key.0 as usize % SHARDS].lock().unwrap()
    }

    /// Where a mark of this key is.
    pub fn find(&self, key: Key) -> Option<(Arc<Run>, usize)> {
        self.shard(&key).iter().find_map(|marks| marks.get(&key)).map(|(run, i)| (run.clone(), *i as usize))
    }

    /// Others may take over what is between the marks of this run.
    pub fn add(&self, run: &mut Run) {
        // (nothing can be taken from a mark if there is none behind it to go on from)
        if let Some(last) = run.marks.iter().rposition(|m| m.over != NEVER) {
            // Most of a run was often taken over from others, where it can still be found.
            let mut new = (0..last).filter(|&i| self.find(run.marks[i].key).is_none());
            let Some(from) = new.next() else { return run.clear() };
            let last = (new.last().unwrap_or(from) + BEHIND).min(last);
            let mut own = Run::default();
            own.take(run, from..last + 1);
            own.marks.shrink_to_fit();
            own.held.shrink_to_fit();
            own.refs.shrink_to_fit();
            own.tempos.shrink_to_fit();
            let (run, last) = (Arc::new(own), last - from);
            // (of a passage that repeats itself, from its beginning: more of it follows there)
            for i in (0..last).rev() {
                let key = run.marks[i].key;
                let mut shard = self.shard(&key);
                if shard[0].len() >= MOST {
                    shard.swap(0, 1);
                    shard[0].clear();
                }
                shard[0].insert(key, (run.clone(), i as u32));
            }
        }
        run.clear();
    }
}
