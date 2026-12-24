//! The engine's track reading on a thread of its own.
//!
//! Reading the tracks never depends on what the skipper decides, so a reader thread can run
//! ahead of the engine: it walks the tracks tick by tick as the serial engine does and hands
//! over each tick's records, track by track, in blocks. The engine plays them through the
//! same note-off queue and skipper as before, so its messages are exactly the serial ones.

use super::*;

/// A tick's records as the reader saw them.
#[derive(Clone, Copy)]
pub(super) enum Rec {
    /// The records after this, up to the next `Tick`, are at this tick.
    Tick(u64),
    /// The records after this are this track's.
    Track(u32),
    Note { ch: u8, key: u8, vel: u8, dur: Option<u32> },
    /// A bulk run (`TrackReader::same_tick_run`), right after a note.
    Run { ch: u8, vel: u8, n: u8, dur: Option<u32>, keys: [u8; 16] },
    Other { status: u8, d1: u8, d2: u8 },
    Sysex { status: u8, at: usize, len: u32 },
}

/// `Due::Track` of the reader's next tick in the engine's queue, standing for the tracks'.
pub(super) const READER: u32 = u32::MAX;

/// Records per block, about. A dense tick takes several, so that the engine can play its first
/// notes while the rest are read.
const BLOCK: usize = 4096;
/// Blocks the reader may be ahead.
const BLOCKS_AHEAD: usize = 8;

/// A block of records, and for each `Rec::Track` in it (in order) where that track's reader
/// stood before it read them: what `Pipe::finish` hands back.
type Block = (Vec<Rec>, Vec<TrackReader>);

/// The engine's end of the reader thread.
pub(super) struct Pipe {
    rx: Receiver<Block>,
    spare: Sender<Block>,
    block: Vec<Rec>,
    starts: Vec<TrackReader>,
    pub(super) at: usize,
    stop: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<Vec<TrackReader>>>,
}

impl Pipe {
    /// Start reading `readers` from their positions; `due` holds each track's next tick.
    pub(super) fn new(song: Arc<SongData>, readers: Vec<TrackReader>, due: RadixHeap<u32>) -> Self {
        let (tx, rx) = crossbeam_channel::bounded(BLOCKS_AHEAD);
        let (spare, spares) = crossbeam_channel::bounded(BLOCKS_AHEAD + 2);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let reader = thread::Builder::new()
            .name("engine-reader".into())
            .spawn(move || {
                raise_thread_priority();
                read(&song, readers, due, tx, spares, &flag)
            })
            .expect("spawn reader thread");
        Self { rx, spare, block: Vec::new(), starts: Vec::new(), at: 0, stop, reader: Some(reader) }
    }

    /// The next record, not taken yet (waiting for the reader if it has to).
    #[inline]
    fn peek(&mut self) -> Option<Rec> {
        if self.at == self.block.len() {
            let (next, starts) = self.rx.recv().ok()?;
            let old = (std::mem::replace(&mut self.block, next), std::mem::replace(&mut self.starts, starts));
            let _ = self.spare.try_send(old);
            self.at = 0;
        }
        self.block.get(self.at).copied()
    }

    /// The next tick with records, if the one before it has been taken.
    pub(super) fn peek_tick(&mut self) -> Option<u64> {
        match self.peek() {
            Some(Rec::Tick(t)) => Some(t),
            _ => None,
        }
    }

    /// Take the next record of the tick being played; None once it has no more.
    #[inline]
    pub(super) fn next_rec(&mut self) -> Option<Rec> {
        let rec = self.peek().filter(|r| !matches!(r, Rec::Tick(_)))?;
        self.at += 1;
        Some(rec)
    }

    /// Stop the reader and give back every track's reader positioned where the engine stands
    /// (the records it has not taken yet are unread again), without reading the tracks anew.
    /// The engine must be between ticks.
    pub(super) fn finish(mut self) -> Vec<TrackReader> {
        self.stop.store(true, Ordering::Release);
        // Everything the reader read and the engine did not take: the rest of this block,
        // then the blocks in the channel and the last one it sends as it stops.
        let mut rest = vec![(std::mem::take(&mut self.block), std::mem::take(&mut self.starts), self.at)];
        while let Ok((block, starts)) = self.rx.recv() {
            rest.push((block, starts, 0));
        }
        let mut readers = self.reader.take().expect("reader thread").join().expect("reader thread panicked");
        let mut seen = vec![false; readers.len()];
        for (block, starts, from) in &rest {
            let mut k = block[..*from].iter().filter(|r| matches!(r, Rec::Track(_))).count();
            for rec in &block[*from..] {
                if let Rec::Track(i) = *rec {
                    // A track's first appearance after the engine's position: where its
                    // reader stood then is where the engine stands.
                    if !std::mem::replace(&mut seen[i as usize], true) {
                        readers[i as usize] = starts[k];
                    }
                    k += 1;
                }
            }
        }
        readers
    }
}

impl Drop for Pipe {
    /// Dropped without `finish` (a seek): the reader stops at its next record instead of
    /// reading on until it next sends.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn read(
    song: &SongData,
    mut readers: Vec<TrackReader>,
    mut due: RadixHeap<u32>,
    tx: Sender<Block>,
    spares: Receiver<Block>,
    stop: &AtomicBool,
) -> Vec<TrackReader> {
    let (mut tracks, mut keys) = (Vec::new(), [0u8; 16]);
    let fresh = |spares: &Receiver<Block>| {
        let (mut b, mut s) = spares.try_recv().unwrap_or_else(|_| (Vec::with_capacity(BLOCK * 2), Vec::new()));
        b.clear();
        s.clear();
        (b, s)
    };
    // Hand the block over for an empty one; false if the engine moved on (a seek).
    let hand_over = |block: &mut Vec<Rec>, starts: &mut Vec<TrackReader>| {
        let next = fresh(&spares);
        tx.send((std::mem::replace(block, next.0), std::mem::replace(starts, next.1))).is_ok()
    };
    let (mut block, mut starts) = fresh(&spares);
    'ticks: while let Some(tick) = due.min_key() {
        due.take_min(&mut tracks);
        tracks.sort_unstable();
        // Where the tick starts in the block, and the first of its tracks that does.
        let (mut tick_at, mut starts_at, mut first) = (block.len(), starts.len(), 0);
        block.push(Rec::Tick(tick));
        for (n, &i) in tracks.iter().enumerate() {
            let data = song.midi.track(i as usize);
            let r = &mut readers[i as usize];
            block.push(Rec::Track(i));
            starts.push(*r);
            while let Some(rec) = r.next_at(data, tick) {
                match rec {
                    Record::Note { ch, key, vel, dur } => {
                        block.push(Rec::Note { ch, key, vel, dur });
                        while block.len() < BLOCK {
                            let Some((ch, vel, dur, n)) = r.same_tick_run(data, &mut keys) else { break };
                            block.push(Rec::Run { ch, vel, n: n as u8, dur, keys });
                        }
                    }
                    Record::Other { status, d1, d2 } => block.push(Rec::Other { status, d1, d2 }),
                    Record::Sysex { status, at, len } => block.push(Rec::Sysex { status, at, len }),
                }
                if stop.load(Ordering::Relaxed) {
                    // Stopped mid-tick (a dense one takes long to read, and the engine waits
                    // in `finish`): unread it, so the hand-back sees it as never read. (What was
                    // handed over of it is with the engine, which unreads that.)
                    for (&i, s) in tracks[first..].iter().zip(&starts[starts_at..]) {
                        readers[i as usize] = *s;
                    }
                    block.truncate(tick_at);
                    starts.truncate(starts_at);
                    break 'ticks;
                }
                if block.len() >= BLOCK {
                    if !hand_over(&mut block, &mut starts) {
                        return readers;
                    }
                    (tick_at, starts_at, first) = (0, 0, n + 1);
                }
            }
            if let Some(t) = r.peek_tick(data) {
                due.push(t, i);
            }
        }
        tracks.clear();
        if stop.load(Ordering::Acquire) {
            break;
        }
        if block.len() >= BLOCK {
            if !hand_over(&mut block, &mut starts) {
                return readers;
            }
        }
    }
    if !block.is_empty() {
        let _ = tx.send((block, starts));
    }
    readers
}
