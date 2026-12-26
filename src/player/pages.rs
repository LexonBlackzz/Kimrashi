//! The next stretch of the song, laid out ready to play.
//!
//! Playing goes tick by tick over all tracks, but reading a track is fastest straight through.
//! So each track is read to the end of a page in one go, and then the page's entries are put
//! in the order they are played in: by tick, then track, then place in the track. Where every
//! note has a tick of its own, that costs far less than finding the next track each time.

use super::*;

/// Ticks a page covers at most.
pub(super) const SPAN_MOST: u64 = 1 << 14;
/// Notes wanted in the first page, which the engine waits for, and in the later ones. A page
/// may have up to twice as many, or `FULL_MOST` times that if it gets fuller than it looked. (Bigger
/// ones don't stay in the cache between the thread that makes them and the one that plays them, and
/// are slower.)
pub(super) const NOTES_FIRST: usize = 4_096;
pub(super) const NOTES_MOST: usize = 16_384;
/// How much fuller than wanted a page may get before it is thrown away for a shorter one. That is dear: each of its
/// tracks is read again from the start of a chunk, and full ticks between quiet ones would do it all the time.
const FULL_MOST: usize = 4;
/// Pages the reader thread may be ahead.
pub(super) const PAGES_AHEAD: usize = 8;
/// Pages between two looks at every track (see `Maker::soon`).
const SOON_PAGES: u64 = 64;

/// 1 to 16 keys of a track that are struck alike, each as often as `copies` says, or one other record.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Entry {
    /// After `Page::first`.
    pub tick: u32,
    pub track: u32,
    /// Notes: where their keys start in `Page::keys`. SysEx: its place in `Page::sysex`.
    pub at: u32,
    /// Notes: their length + 1, 0 if never released.
    pub dur: u32,
    /// 0x90 and the channel for notes, 0xF0 and up for SysEx.
    pub status: u8,
    /// Other records: the first data byte.
    pub vel: u8,
    /// Other records: the second data byte.
    pub n: u8,
    /// Notes: how many each key is.
    pub copies: u8,
}

#[derive(Default)]
pub(super) struct Page {
    pub first: u64,
    /// By tick, then track, then place in the track.
    pub entries: Vec<Entry>,
    pub keys: Vec<u8>,
    pub sysex: Vec<SysexRef>,
}

impl Page {
    /// 16 keys from `at` on, whatever of them belongs to the entry there: copying a fixed
    /// number is quicker. (After the last entry's come 16 more.)
    #[inline]
    pub(super) fn keys16(&self, at: u32) -> [u8; 16] {
        self.keys[at as usize..][..16].try_into().unwrap()
    }
}

/// Makes a song's pages one after another.
#[derive(Default)]
pub(super) struct Maker {
    places: Vec<Place>,
    /// Each track's, which goes on where it was: finding its place again would take longer than what a page
    /// has of most tracks.
    readers: Vec<ChordReader>,
    /// The tick of each track's next record, u64::MAX if it has none.
    next: Vec<u64>,
    /// The tracks whose next record is before `soon_end`, in order. A song can have tens of
    /// thousands of tracks and a page notes of a few hundred, so only these are looked at.
    soon: Vec<u32>,
    soon_end: u64,
    /// Ticks to put in a page, and notes wanted in it, now and at most.
    span: u64,
    want: usize,
    most: usize,
    /// The tracks read for the page, and where each one's reader stood before it.
    starts: Vec<(u32, Place)>,
    /// Scratch for putting the entries in order.
    counts: Vec<u32>,
    sorted: Vec<Entry>,
}

impl Maker {
    /// `want` notes in the first page, twice as many in each one after it up to `most`.
    pub(super) fn new(song: &SongData, places: Vec<Place>, want: usize, most: usize) -> Self {
        let next = places.iter().enumerate().map(|(i, r)| r.next_tick(song.midi.track(i)).unwrap_or(u64::MAX)).collect();
        let readers = vec![ChordReader::default(); places.len()];
        Self { places, readers, next, soon: Vec::new(), soon_end: 0, span: 256, want, most, starts: Vec::new(), counts: Vec::new(), sorted: Vec::new() }
    }

    /// Put the next page in `page`, whose buffers are reused. False at the end of the song.
    pub(super) fn fill(&mut self, song: &SongData, page: &mut Page) -> bool {
        let (next, soon_end) = (&self.next, self.soon_end);
        page.first = u64::MAX;
        self.soon.retain(|&i| {
            page.first = page.first.min(next[i as usize]);
            next[i as usize] < soon_end
        });
        // (The page may be up to `span` long, but no longer: it only gets shorter below.) And
        // pages that got much shorter don't go on with what a quiet passage took for soon.
        if self.soon.is_empty() || page.first.saturating_add(self.span) > soon_end || soon_end - page.first > 2 * self.span * SOON_PAGES {
            page.first = next.iter().copied().min().unwrap_or(u64::MAX);
            if page.first == u64::MAX {
                return false;
            }
            self.soon_end = page.first.saturating_add(self.span * SOON_PAGES);
            self.soon.clear();
            self.soon.extend((0..next.len() as u32).filter(|&i| next[i as usize] < self.soon_end));
        }
        let records = loop {
            match self.read(song, page) {
                Some(records) => break records,
                None => self.span /= 2,
            }
        };
        for &(i, _) in &self.starts {
            self.next[i as usize] = self.places[i as usize].next_tick(song.midi.track(i as usize)).unwrap_or(u64::MAX);
        }
        if self.starts.len() > 1 {
            self.sort(page);
        }
        if records < self.want / 2 {
            self.span = (self.span * 2).min(SPAN_MOST);
        } else if records > 2 * self.want {
            self.span = (self.span / 2).max(1);
        }
        self.want = (self.want * 2).min(self.most);
        true
    }

    /// Read `span` ticks into `page`, track by track, and return how many records that is. If
    /// it is too many everything stays as it was (None), unless it is a single tick: then the
    /// page ends inside it, and the next one goes on from there. (But what a track strikes at once
    /// stays together, however much that is.)
    fn read(&mut self, song: &SongData, page: &mut Page) -> Option<usize> {
        page.entries.clear();
        page.keys.clear();
        page.sysex.clear();
        self.starts.clear();
        let end = page.first.saturating_add(self.span);
        // (With a bulk run on top the buffers stay within a power of two, so they don't double.)
        let limit = 2 * self.want.max(16) - 16;
        let most = if self.span > 1 { FULL_MOST * limit } else { limit };
        // No more entries or keys than records, and 16 keys are written at a time.
        page.entries.reserve(limit + 16);
        page.keys.resize(limit + 48, 0);
        let (mut records, mut at) = (0, 0);
        for i in self.soon.iter().map(|&i| i as usize) {
            if self.next[i] >= end {
                continue;
            }
            let place = &mut self.places[i];
            self.starts.push((i as u32, *place));
            let reader = &mut self.readers[i];
            let (first, entries, keys, sysex) = (page.first, &mut page.entries, &mut page.keys, &mut page.sysex);
            reader.read_to(song.midi.track(i), place, end, |tick, moment| {
                let entry = Entry { tick: (tick - first) as u32, track: i as u32, ..Default::default() };
                match moment {
                    Moment::Chords(chords) => for c in chords {
                        // Its keys once, and for up to `RUNS_MOST` copies an entry for every 16 of them.
                        if keys.len() < at + 128 + 16 {
                            keys.resize(2 * at + 256, 0);
                        }
                        let n = c.write_keys((&mut keys[at..][..128]).try_into().unwrap());
                        // (Every field at once: an entry put together elsewhere and copied is slower.)
                        let (from, tick) = (at, (tick - first) as u32);
                        let entry = |at: usize, n: usize, copies: u8| Entry { tick, track: i as u32, at: at as u32, dur: c.len, status: 0x90 | c.ch(), vel: c.vel, n: n as u8, copies };
                        at += n;
                        records += n * c.copies as usize;
                        if n <= 16 && c.copies == 1 {
                            entries.push(entry(from, n, 1)); // (most are like this)
                            continue;
                        }
                        let mut left = c.copies;
                        while left > 0 {
                            let copies = left.min(RUNS_MOST as u32) as u8;
                            left -= copies as u32;
                            entries.extend((0..n).step_by(16).map(|k| entry(from + k, (n - k).min(16), copies)));
                        }
                    },
                    Moment::Other(Record::Sysex { status, at, len }) => {
                        sysex.push(SysexRef { status, at, len });
                        entries.push(Entry { status, at: sysex.len() as u32 - 1, ..entry });
                        records += 1;
                    }
                    Moment::Other(Record::Other { status, d1, d2 }) => {
                        entries.push(Entry { status, vel: d1, n: d2, ..entry });
                        records += 1;
                    }
                    Moment::Other(Record::Note { .. }) => unreachable!("notes come as chords"),
                }
                records <= most
            });
            if records > most {
                if self.span == 1 {
                    break;
                }
                for &(i, start) in &self.starts {
                    self.places[i as usize] = start;
                }
                return None;
            }
        }
        page.keys.resize(at + 16, 0); // see `keys16`
        Some(records)
    }

    /// Put the entries, which are by track, in the order of their ticks. (They are moved: going
    /// through an index instead costs the engine more than this does.)
    fn sort(&mut self, page: &mut Page) {
        self.counts.clear();
        self.counts.resize(self.span as usize + 1, 0);
        for e in &page.entries {
            self.counts[e.tick as usize + 1] += 1;
        }
        let mut sum = 0;
        for n in &mut self.counts {
            sum += *n;
            *n = sum;
        }
        self.sorted.clear();
        self.sorted.resize(page.entries.len(), Entry::default());
        for e in &page.entries {
            let to = &mut self.counts[e.tick as usize];
            self.sorted[*to as usize] = *e;
            *to += 1;
        }
        std::mem::swap(&mut page.entries, &mut self.sorted);
    }
}

/// The pages as the engine plays them.
pub(super) struct Pages {
    /// The page being played, and the next entry in it.
    pub page: Page,
    pub at: usize,
    from: From,
}

enum From {
    /// Made when the engine needs the next one.
    Here(Maker),
    /// Made ahead by a thread.
    Ahead(Reader),
}

struct Reader {
    rx: Receiver<Page>,
    /// Played pages, whose buffers it uses again.
    spare: Sender<Page>,
    stop: Arc<AtomicBool>,
}

impl Drop for Reader {
    /// The thread ends with the page it is making.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Pages {
    /// Pages from where `places` stand, made on this thread. They are small: it is
    /// kept waiting for them.
    pub(super) fn here(song: &SongData, places: Vec<Place>) -> Self {
        Self { page: Page::default(), at: 0, from: From::Here(Maker::new(song, places, NOTES_FIRST, NOTES_FIRST)) }
    }

    /// Let a thread of its own make them from now on. (Nothing happens if one does.)
    pub(super) fn read_ahead(&mut self, song: &Arc<SongData>) {
        let From::Here(maker) = &mut self.from else { return };
        let mut maker = std::mem::take(maker);
        maker.most = NOTES_MOST;
        let (tx, rx) = crossbeam_channel::bounded(PAGES_AHEAD);
        let (spare, spares) = crossbeam_channel::bounded::<Page>(PAGES_AHEAD + 2);
        let stop = Arc::new(AtomicBool::new(false));
        let (song, flag) = (song.clone(), stop.clone());
        thread::Builder::new()
            .name("engine-reader".into())
            .spawn(move || {
                raise_thread_priority();
                while !flag.load(Ordering::Acquire) {
                    let mut page = spares.try_recv().unwrap_or_default();
                    if !maker.fill(&song, &mut page) || tx.send(page).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn reader thread");
        self.from = From::Ahead(Reader { rx, spare, stop });
    }

    /// The tick of the next entry (waiting for its page if it has to), None at the end.
    #[inline]
    pub(super) fn next_tick(&mut self, song: &SongData) -> Option<u64> {
        loop {
            if let Some(e) = self.page.entries.get(self.at) {
                return Some(self.page.first + e.tick as u64);
            }
            if !self.turn(song) {
                return None;
            }
        }
    }

    /// On to the next page; false if there is none.
    #[cold]
    fn turn(&mut self, song: &SongData) -> bool {
        match &mut self.from {
            From::Here(maker) => {
                if !maker.fill(song, &mut self.page) {
                    return false;
                }
            }
            From::Ahead(reader) => {
                let Ok(next) = reader.rx.recv() else { return false };
                let _ = reader.spare.try_send(std::mem::replace(&mut self.page, next));
            }
        }
        self.at = 0;
        true
    }

}

#[cfg(test)]
mod tests {
    use super::super::tests::{chord_song, dense_song, runs_song};
    use super::*;

    /// All pages of a song.
    fn pages(song: &SongData, want: usize, most: usize) -> Vec<Page> {
        let mut maker = Maker::new(song, vec![Place::default(); song.midi.tracks.len()], want, most);
        let mut pages = vec![];
        loop {
            let mut page = Page::default();
            if !maker.fill(song, &mut page) {
                return pages;
            }
            pages.push(page);
        }
    }

    /// Notes and other records of a page.
    fn records(page: &Page) -> usize {
        page.entries.iter().map(|e| if e.status & 0xF0 == 0x90 { e.n as usize * e.copies as usize } else { 1 }).sum()
    }

    /// The last tick of a page.
    fn last(page: &Page) -> u64 {
        page.first + page.entries.last().unwrap().tick as u64
    }

    /// Every record of a page with its tick and track.
    fn taken_apart(page: &Page) -> Vec<(u64, u32, Record)> {
        let mut out = vec![];
        for e in &page.entries {
            let tick = page.first + e.tick as u64;
            match e.status {
                0x90..=0x9F => for _ in 0..e.copies {
                    out.extend(page.keys[e.at as usize..][..e.n as usize].iter().map(|&key| {
                        (tick, e.track, Record::Note { ch: e.status & 15, key, vel: e.vel, dur: e.dur.checked_sub(1) })
                    }));
                },
                0xF0.. => {
                    let x = page.sysex[e.at as usize];
                    out.push((tick, e.track, Record::Sysex { status: x.status, at: x.at, len: x.len }));
                }
                status => out.push((tick, e.track, Record::Other { status, d1: e.vel, d2: e.n })),
            }
        }
        out
    }

    #[test]
    fn pages_hold_every_record_in_the_order_of_the_file() {
        let long = crate::song::tests::song_past_32_bits().0;
        for (name, song) in [("dense", dense_song("pages", 5)), ("chords", chord_song()), ("runs", runs_song()), ("long", long)] {
            let mut want_list = vec![];
            for i in 0..song.midi.tracks.len() {
                want_list.extend(song.midi.track(i).records().map(|(tick, rec)| (tick, i as u32, rec)));
            }
            want_list.sort_by_key(|x| x.0); // stable: tracks in order, and each one's records too
            // (what a track strikes at once is never split)
            let most_at_once = want_list.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)).map(|c| c.len()).max().unwrap();
            for (want, most) in [(1, 1), (7, 100), (4_096, 65_536)] {
                let pages = pages(&song, want, most);
                let got: Vec<_> = pages.iter().flat_map(taken_apart).collect();
                // (the copies of keys struck more than once come key by key, or all keys again and again)
                let in_order = |list: &[(u64, u32, Record)]| {
                    let mut list = list.to_vec();
                    let note = |x: &(u64, u32, Record)| matches!(x.2, Record::Note { .. }).then_some((x.0, x.1));
                    for c in list.chunk_by_mut(|a, b| note(a).is_some() && note(a) == note(b)) {
                        c.sort_by_key(|x| if let Record::Note { ch, key, vel, dur } = x.2 { (ch, key, vel, dur) } else { unreachable!() });
                    }
                    list
                };
                assert!(in_order(&got) == in_order(&want_list), "{name}, {want}..{most}");
                for page in &pages {
                    assert!(page.entries.iter().all(|e| (e.tick as u64) < SPAN_MOST));
                    assert!(records(page) <= FULL_MOST * 2 * most.max(16) + most_at_once, "{} records in a page", records(page));
                }
            }
        }
    }

    #[test]
    fn a_tick_bigger_than_a_page_takes_several() {
        let pages = pages(&chord_song(), 1_000, 1_000);
        let carried_on = pages.windows(2).filter(|w| last(&w[0]) == w[1].first).count();
        assert!(carried_on >= 50, "{carried_on}");
        // A page is only as full as it can be when there is no way to make it shorter.
        assert!(pages.iter().all(|p| records(p) <= FULL_MOST * 1_984 || last(p) == p.first));
    }

    #[test]
    fn a_full_tick_after_a_quiet_one_shares_its_page() {
        // 100 tracks: a tick with a note of each, then one with 30 of each, and so on. (Reading the two, throwing
        // them away for being too many, and reading the first alone took ten times as long on Septette.)
        let mut trk = vec![];
        for _ in 0..200 {
            trk.extend([1, 0x90, 1, 100, 0, 0x80, 1, 0, 1, 0x90, 10, 100]);
            trk.extend((11..40u8).flat_map(|k| [0, k, 100]));
            trk.extend((10..40u8).flat_map(|k| [0, k, 0]));
        }
        let mut file = b"MThd\0\0\0\x06\0\x01\0\x64\0\x60".to_vec();
        for _ in 0..100 {
            file.extend(b"MTrk");
            file.extend((trk.len() as u32).to_be_bytes());
            file.extend(&trk);
        }
        let path = super::super::tests::temp_mid("full_ticks");
        std::fs::write(&path, file).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let _ = std::fs::remove_file(&path);
        let pages = pages(&song, 1_000, 1_000);
        assert_eq!(pages.iter().map(records).sum::<usize>(), 200 * 100 * 31);
        assert!(pages.len() < 450, "{} pages", pages.len()); // (600 if each full tick is read alone)
    }

    /// 300 tracks of ten notes, each starting 500 ticks after the one before, but every
    /// seventh at the very start too. They come after `quiet` ticks with a note now and then.
    fn relay_song(quiet: u32) -> Arc<SongData> {
        let mut file = b"MThd\0\0\0\x06\0\x01\x01\x2C\0\x60".to_vec();
        let vlq = |t: u32| [(t >> 14) as u8 | 0x80, (t >> 7) as u8 | 0x80, t as u8 & 0x7F];
        for i in 0..300u32 {
            let mut trk = vec![];
            if i % 7 == 0 {
                trk.extend([0, 0x90, 20, 90, 0, 0x80, 20, 0]);
            }
            let mut wait = quiet + i * 500;
            while i == 0 && wait > 0 {
                trk.extend(vlq(5_000));
                trk.extend([0x90, 21, 90, 0, 0x80, 21, 0]);
                wait -= 5_000;
            }
            trk.extend(vlq(wait));
            for k in 0..10 {
                trk.extend([0x90, 30 + k, 90, 100, 0x80, 30 + k, 0, 0]);
            }
            trk.extend([0xFF, 0x2F, 0]);
            file.extend_from_slice(b"MTrk");
            file.extend_from_slice(&(trk.len() as u32).to_be_bytes());
            file.extend_from_slice(&trk);
        }
        let path = super::super::tests::temp_mid("relay");
        std::fs::write(&path, file).unwrap();
        let song = SongData::load(&path, 127, &Default::default()).unwrap();
        let _ = std::fs::remove_file(&path);
        song
    }

    #[test]
    fn a_page_only_looks_at_the_tracks_that_play_soon() {
        // Also after a quiet passage, whose pages are long.
        for quiet in [0, 300_000] {
            let song = relay_song(quiet);
            let n = song.midi.tracks.len();
            let mut want = vec![];
            for i in 0..n {
                want.extend(song.midi.track(i).records().map(|(tick, rec)| (tick, i as u32, rec)));
            }
            want.sort_by_key(|x| x.0);
            let mut maker = Maker::new(&song, vec![Place::default(); n], 16, 16);
            let (mut got, mut looked, mut pages, mut page) = (vec![], 0, 0, Page::default());
            while maker.fill(&song, &mut page) {
                got.extend(taken_apart(&page));
                if page.first >= quiet as u64 {
                    (looked, pages) = (looked + maker.soon.len(), pages + 1);
                }
            }
            assert!(got == want);
            assert!(pages > 100 && looked < pages * n / 3, "{looked} tracks looked at in {pages} pages, of {n}, after {quiet} quiet ticks");
        }
    }

    #[test]
    fn an_entry_is_20_bytes() {
        assert_eq!(std::mem::size_of::<Entry>(), 20);
    }

    #[test]
    fn songs_without_notes_have_no_pages_or_only_controllers() {
        let song = |track: &[u8]| {
            let mut file = b"MThd\0\0\0\x06\0\x01\0\x01\0\x60MTrk".to_vec();
            file.extend_from_slice(&(track.len() as u32).to_be_bytes());
            file.extend_from_slice(track);
            let path = super::super::tests::temp_mid("few");
            std::fs::write(&path, file).unwrap();
            let song = SongData::load(&path, 127, &Default::default()).unwrap();
            let _ = std::fs::remove_file(&path);
            song
        };
        assert!(pages(&song(&[0, 0xFF, 0x2F, 0]), 4_096, 4_096).is_empty());
        let one = pages(&song(&[5, 0xB3, 7, 100, 0, 0xFF, 0x2F, 0]), 4_096, 4_096);
        assert_eq!(one.len(), 1);
        assert_eq!(taken_apart(&one[0]), [(5, 0, Record::Other { status: 0xB3, d1: 7, d2: 100 })]);
    }
}
