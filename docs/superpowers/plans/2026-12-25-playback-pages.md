# Playback Pages Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The engine plays the next stretch of the song from pages laid out ahead by the reader thread, so that songs with a new tick on almost every note (gold2's ending) play 3-4 times faster and stay audible, with exactly today's messages.

**Architecture:** Note-offs move out of the queue they share with the tracks into a ring with a slot per tick (`offs.rs`). A page maker reads every track straight through to the end of the page and puts the entries in tick order (`pages.rs`), on the reader thread or, on small machines, in the engine. The engine walks both in one loop per slice.

**Tech Stack:** Rust 2021, crossbeam-channel, no new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-25-playback-and-loading-design.md`, part 1. Part 2 (loading) gets a plan of its own.

## Global Constraints

- At the same skipping interval, every song sends exactly the messages it sends today, in the same order. None gets slower.
- A step that fails its check stops the work: report the numbers, don't tune on.
- Memory: the ring about 150 KB; pages 10-15 MB in the densest songs, 30 MB at the very most; nothing that grows with the song. Ticks are `u64`, but no stored entry gets bigger for it.
- The far heap is only looked at through `min_key_below`, never `min_key`.
- The skipper's rules, `regulate` once per slice, the slice limits (500 µs of song, 8,192 messages) and one timestamp for all parts of a divided tick stay as they are.
- Work on the branch `playback-pages`. Don't push. Commit messages: a plain sentence like the ones in `git log`, no `Co-Authored-By` or "Generated with" lines.
- Leave the untracked files in the repository root alone.
- Before timing anything, look for `RobloxPlayerBeta` and `javaw`. If one is running, build and test on cores `0xF000` at idle priority and leave the timings for later. Stop only processes you started, by their id.

## Checks used throughout

`D:\kim-scratch\dense\check.ps1` plays whole songs through the engine alone. `D:\kim-scratch\plain\kimrashi.exe` is today's build (db64819). Its hashes are in `D:\kim-scratch\dense\baseline_hash.txt`:

| song | interval 0 | 2000 | 960000000 |
|---|---|---|---|
| gold2a | 4835f50c9a523f6d | 4835f50c9a523f6d | 8639d2740f8c3bad |
| gold2b | 4835f50c9a523f6d | 4835f50c9a523f6d | 7666b0b7aca8f335 |
| hypernova | 93bde863ddb5f266 | 1fa987f11286cd5c | 1ae4618c763ec0b6 |
| apostle | 5300f0f98dabaf01 | f5415ff7287705f7 | cacf46212a49f8ef |
| nuker2 | 2b74e23f4141d497 | 86196a1aace06f97 | a5ad8d455e16bc49 |
| nuker3f3 | 71065d2413507f06 | 3648902a6e7d7f54 | 0643781bf8f91b02 |
| nuker4 | 81825481a8e07565 | 3266d74a325f8643 | 7d5e1f794ca30675 |

(The benchmark's ticks last 1 ms, so 960000000 stands for 2 ms at gold2's final tempo.)

- **Build:** `cargo build --release; New-Item -ItemType Directory -Force D:\kim-scratch\pages; Copy-Item target\release\kimrashi.exe D:\kim-scratch\pages\`
- **Hash check:** `D:\kim-scratch\dense\check.ps1 -Exe D:\kim-scratch\pages\kimrashi.exe`, once as it is and once with `-Env @{ENGINE_PIPE=1}` (about 2 minutes each, run it in the background). Every hash is the one in the table.
- **Speed check:** `check.ps1 -Exe <exe> -Speed -Only <song> -Env @{ENGINE_PIPE=1} -Intervals 0,960000000`, today's build and the new one in turn, three times each. "No slower" means the best of three is at least 97% of today's best of three (runs differ by about that much). Songs: all in the table, and `funky` (one run of each build at interval 0 is enough there: 2.3 billion notes).

Today's build with the reader, in M notes/s at interval 0 / 960000000: gold2a 31 / 45, gold2b 33 / 49, hypernova 71 / 136, nuker2 140 / not measured, funky 199 / not measured.
- **Tests:** `cargo test --release`. All pass, no new warnings.

## Review Focus

1. **Seeking again and again (scrubbing), also inside a dense tick:** each seek leaves the old reader thread behind at once; no threads or memory pile up. Test in Task 3.
2. **Notes that end far away or never, and long silences:** a note-off beyond the ring (16,384 ticks), or billions of ticks on, comes at its tick, and the engine doesn't step through the gap. Tests in Task 1.
3. **A chord bigger than a page (DYHTM: 92 M notes on one tick):** it plays whole and in order, and pages stay within their size. Test in Task 2.
4. **Machines with fewer than 4 cores:** without the reader thread the messages are the same. Tests in Tasks 3 and 4 run both ways.
5. **Songs with nothing to play, only controllers, or 20,000 tracks:** they end or play as today. Tests in Tasks 2 and 3.

---

### Task 1: Note-offs in a ring

**Files:**
- Create: `src/player/offs.rs`
- Modify: `src/player.rs` (`Due`, `OffRun`, `RUNS_MOST`, `NO_RUN_GROUPS`, `Cursor`, `SeekResult::same_as`, `Cursor::seek_from`, `Engine`, tests), `src/player/par.rs` (`enter_parallel`, `leave_parallel`, `pending_offs`), `src/player/pipe.rs` (only what no longer compiles)

**Interfaces:**
- Consumes: `RadixHeap<T>` with `push`, `min_key_below`, `take_min`, `last_at`, `len`, `items`.
- Produces, all `pub(super)` in `offs.rs`:

```rust
pub const RING: usize = 1 << 14;
/// One queue entry: a note-off, or the note-offs of this many runs from this one on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Off { Key(u8, u8), Run(u32, u8) }
#[derive(Clone, Copy)]
pub struct OffRun { pub ch: u8, pub n: u8, pub keys: [u8; 16] }

impl Offs {
    pub fn new() -> Self;
    /// `tick` is never before the tick the ring stands at.
    pub fn push(&mut self, tick: u64, ch: u8, key: u8);
    pub fn push_run(&mut self, tick: u64, run: OffRun);
    /// The first tick below `limit` with note-offs; the ring then stands there. If there is
    /// none it stands at `limit` (or stays, if `limit` is u64::MAX).
    pub fn next_below(&mut self, limit: u64) -> Option<u64>;
    /// Take the first entry at the tick the ring stands at.
    pub fn pop(&mut self) -> Option<Off>;
    pub fn run(&self, i: u32) -> OffRun;
    pub fn free(&mut self, from: u32, n: u8);
    pub fn len(&self) -> usize;
    /// `len`, with a run counted as 16 (what `Engine::pending_offs` returns today).
    pub fn pending(&self) -> usize;
    /// Every note-off as (tick, channel, key), in no order.
    pub fn keys(&self) -> impl Iterator<Item = (u64, u8, u8)> + '_;
}
```

- `Cursor` becomes `{ readers: Vec<TrackReader>, tracks: RadixHeap<u32>, offs: Offs }`. `Due` is gone.

- [ ] **Step 1: Write the failing tests** in `offs.rs`

`the_ring_gives_note_offs_in_the_order_they_were_added`: against a `BTreeMap<u64, Vec<(u8, u8)>>`, 3,000 rounds each from the starts 0, `(1 << 32) - 500` and `3 << 32`. A round adds up to 4 single note-offs or runs of 2-16 keys at `now` plus one of `[0, 1, 50, 16_383, 16_384, 16_385, 1 << 20, 1 << 33]`, then asks `next_below(limit)` with `limit` 0 to 40,000 ticks on. Assertions, with each `Off::Run` flattened to its keys:

```rust
assert_eq!(offs.next_below(limit), model.first_key_value().map(|(&t, _)| t).filter(|&t| t < limit));
assert_eq!(popped, model.remove(&at).unwrap_or_default(), "at {at}"); // at = the tick found, or `limit`
assert_eq!(offs.keys().count(), model.values().map(Vec::len).sum::<usize>());
```

`a_long_silence_is_jumped_over`: note-offs at 5 and `1 << 40`. `next_below(u64::MAX)` gives 5, then `1 << 40`, then `None`. (Walking there would not finish.)

`the_ring_is_small`: `size_of::<Node>() == 12`, and slots plus bits take 133,120 bytes.

- [ ] **Step 2: Run them:** `cargo test --release offs::` fails to compile: `Offs` is missing.

- [ ] **Step 3: Write `offs.rs`**

Each slot is (first, last) into a pool of `Node { off: Off, next: u32 }` with a free list. A bit per slot says whether it holds any. `horizon` is the first tick outside the ring:

- `push` goes to the slot if `tick < horizon`, else to `far: RadixHeap<Off>`.
- When the ring moves to a tick less than `RING / 2` before `horizon`, `horizon` becomes that tick + `RING` and everything `far.min_key_below(horizon)` finds goes into its slot. A slot cannot hold anything yet at that point, so the order stays that of adding.
- With nothing in the ring, `next_below` asks `far.min_key_below(limit)` and jumps there.
- `push_run` keeps today's rules (`Engine`'s `run!`): a run of 1 is a `Key`; it joins the last entry at its tick if that is a `Run` whose runs end right before it and has fewer than `RUNS_MOST` (64); with `NO_RUN_GROUPS` every key is an entry of its own.

- [ ] **Step 4: Run them:** `cargo test --release offs::` passes.

- [ ] **Step 5: Use it in the engine**

- `Engine::next_tick`: `let t = tracks.min_key()`, then `offs.next_below(t.unwrap_or(u64::MAX)).or(t)`.
- `process_part` pops note-offs until none are left at `tick`, then takes the tick's tracks. `due_buf` and `due_at` go. In their place `offs_done: bool` says that an unfinished tick is past its note-offs, so that those of zero-length notes, added meanwhile, wait for the next call as they do today.
- `enter_pipe` and `leave_pipe` leave the note-offs alone and only move `tracks`. `pipe::READER` stands in `tracks`.
- `enter_parallel` takes `offs.keys()`, `leave_parallel` pushes to a new `Offs`.
- `same_as` compares `offs.keys()` sorted.

In the tests, `eng.cur.next_tick()` becomes `eng.next_tick()` and `eng.cur.due` becomes `eng.cur.offs` or `eng.cur.tracks`. In `seek_chases_sounding_notes` the last assertion becomes `assert_eq!(offs, [(192, 0, 60), (384, 1, 48)])` on the sorted `keys()`. No other expected value changes.

- [ ] **Step 6: Check:** all tests pass; hash check; speed check, also once without `ENGINE_PIPE`.

- [ ] **Step 7: Commit:** "Note-offs wait in a ring with a slot per tick"

---

### Task 2: Pages

**Files:**
- Create: `src/player/pages.rs` (declared `#[cfg(test)] mod pages;` until Task 3 uses it)
- Modify: `src/player.rs` (the `mod` line; `dense_song`, `chord_song` and `runs_song` become `pub(super)`)

**Interfaces:**
- Consumes: `TrackReader::{next_before, same_tick_run, peek_tick}`, `SysexRef`.
- Produces, all `pub(super)` in `pages.rs`:

```rust
pub const SPAN_MOST: u64 = 1 << 14;
pub const NOTES_FIRST: usize = 4_096;
pub const NOTES_MOST: usize = 65_536;
pub const PAGES_AHEAD: usize = 8;

/// A run of 1-16 notes that share all but their key, or one other record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Entry {
    pub tick: u32,   // after `Page::first`
    pub track: u32,
    pub at: u32,     // notes: the first key in `Page::keys`; SysEx: the index in `Page::sysex`
    pub dur: u32,    // notes: length + 1, 0 = never released
    pub status: u8,  // 0x90 | channel for notes, 0xF0 and up for SysEx
    pub vel: u8,     // other records: the first data byte
    pub n: u8,       // other records: the second data byte
}
#[derive(Default)]
pub struct Page {
    pub first: u64,
    pub entries: Vec<Entry>, // by tick, then track, then place in the track
    pub keys: Vec<u8>,
    pub sysex: Vec<SysexRef>,
    /// The tracks read for this page, and where each stood before it.
    pub starts: Vec<(u32, TrackReader)>,
}
pub struct Maker; // readers, each track's next tick, span, want, most
impl Maker {
    /// `want` notes in the first page, twice as many in each one after it up to `most`.
    pub fn new(song: &SongData, readers: Vec<TrackReader>, want: usize, most: usize) -> Self;
    /// The next page into `page` (its buffers are reused); false at the end of the song.
    pub fn fill(&mut self, song: &SongData, page: &mut Page) -> bool;
}
```

- [ ] **Step 1: Write the failing tests** in `pages.rs`

`pages_hold_every_record_in_the_order_of_the_file`: for `dense_song("pages", 5)`, `chord_song()`, `runs_song()` and `song_past_32_bits()`, with (want, most) of (1, 1), (7, 100) and (4_096, 65_536). `want_list` is every track's records from `TrackReader::next`, as (tick, track, record), sorted by tick with a stable sort. `got` is all pages taken apart again:

```rust
assert!(got == want_list, "{name}, {want}..{most}");
assert!(page.entries.iter().all(|e| (e.tick as u64) < SPAN_MOST));
assert!(notes(&page) <= 2 * most + 16, "{} notes in a page", notes(&page));
```

`a_chord_bigger_than_a_page_takes_several`: `chord_song()` with (1_000, 1_000). At least 100 pages start at a tick the page before them ended in, and none covers two ticks if it holds over 2,000 notes.

`an_entry_is_20_bytes`: `assert_eq!(size_of::<Entry>(), 20)`.

`songs_without_notes_have_no_pages_or_only_controllers`: a track with only an end marker gives `false` from the first `fill`. A track with one controller gives one page with one entry, `status == 0xB0`.

- [ ] **Step 2: Run them:** `cargo test --release pages::` fails to compile: `Maker` is missing.

- [ ] **Step 3: Write `Maker::fill`**

1. `first` is the smallest next tick of all tracks (a plain pass over a `Vec<u64>`, `u64::MAX` = finished). The page ends at `first + span`; `span` starts at 256.
2. Read each track whose next tick is before the end, in track order, straight through with `next_before(track, end)` and `same_tick_run`. A run goes on in the last entry up to 16 keys, then in a new one.
3. As soon as the page has more than `2 * want` notes and other records: with `span > 1`, put the readers back from `starts`, halve `span` and begin again at 1. With `span == 1`, stop there. The tracks not finished keep `first` as their next tick, so the next page carries on in the same place.
4. If more than one track was read, put the entries in tick order by counting (stable), moving the entries themselves. An index to go through instead cost the engine up to 30% on Hypernova.
5. If the page has less than `want / 2`, double `span` up to `SPAN_MOST`. Double `want` up to `most`.

- [ ] **Step 4: Run them:** `cargo test --release pages::` passes.

- [ ] **Step 5: Commit:** "Pages: the next stretch of the song, read track by track and put in order"

---

### Task 3: The engine plays from pages

**Files:**
- Modify: `src/player/pages.rs`, `src/player.rs` (`Cursor`, `Engine`, `Decoder::apply` and `run`, `bench_engine`, `walk_song`, tests), `src/player/par.rs`
- Delete: `src/player/pipe.rs`

**Interfaces:**
- Consumes: `Maker`, `Page`, `Entry` (Task 2), `Offs` (Task 1).
- Produces:

```rust
// pages.rs
impl Pages {
    /// Made by the engine itself, NOTES_FIRST notes at a time.
    pub fn here(song: &SongData, readers: Vec<TrackReader>) -> Self;
    /// Made by a thread from now on, up to NOTES_MOST notes and PAGES_AHEAD pages ahead.
    pub fn read_ahead(&mut self, song: &Arc<SongData>);
    /// The tick of the next entry, waiting for its page if need be.
    pub fn next_tick(&mut self, song: &SongData) -> Option<u64>;
    /// The readers where the engine stands (between two ticks).
    pub fn finish(self, song: &SongData) -> Vec<TrackReader>;
}
// player.rs
impl Engine {
    fn new(song: Arc<SongData>, cur: Cursor, skipper: Skipper) -> Self;
    /// Go on from another position (a seek), reading here.
    fn restart(&mut self, cur: Cursor);
    fn read_ahead(&mut self);
    fn next_tick(&mut self) -> Option<u64>;
    fn process_tick(&mut self, tick: u64, target_us: u64, us_per_tick: f32, batch: &mut Vec<u32>);
    fn process_part(&mut self, tick: u64, target_us: u64, us_per_tick: f32, batch: &mut Vec<u32>, most: usize) -> bool;
}
```

- `Cursor` becomes `{ readers, offs }`. `Engine` has `song`, `offs` and `pages` instead of `cur`, `pipe` and the track buffers.

- [ ] **Step 1: Change the tests first**

- `enter_pipe(song.clone())` becomes `read_ahead()`; the `song` argument of `process_tick` and `process_part` goes; `Engine::new` gets the song.
- `the_engine_reading_on_a_thread_of_its_own_sends_exactly_the_same`: leaving the reader becomes `eng.pages = Pages::here(&song, std::mem::replace(&mut eng.pages, Pages::here(&song, vec![])).finish(&song))`. Add `("chords", chord_song())` and `("dense", dense_song("ahead", 5))` to its songs.
- `leaving_the_reader_inside_a_dense_tick_hands_back_the_start_of_it` and `leaving_the_reader_before_taking_anything_hands_back_the_start` (20,000 tracks): the expected readers are those of `Cursor::seek(&song, next)`, `next` being the tick of the next entry (`u64::MAX` at the end).
- New, `rendering_gets_every_tick_at_its_time`: `load_random_song("walk")` through `walk_song(&song, 0, u64::MAX, ..)`. The calls that carry messages are exactly the ticks of `want`, each at `tempo.tick_to_time_with_cache(tick, &mut 0)`, with its note-offs (sorted) and then its other messages. This one passes before the change as well.
- New, `seeking_again_and_again_leaves_no_readers_behind`:

```rust
let song = chord_song();
let mut eng = Engine::new(song.clone(), Cursor::seek(&song, 0).cursor, Skipper::new(0, true));
let alone = Arc::strong_count(&song);
for i in 0..300 {
    eng.restart(Cursor::seek(&song, i % 30).cursor);
    eng.read_ahead();
    if i % 3 == 0 { if let Some(t) = eng.next_tick() { eng.process_part(t, 0, 0.0, &mut vec![], 1000); } }
}
eng.restart(Cursor::seek(&song, 0).cursor);
thread::sleep(Duration::from_millis(200));
assert_eq!(Arc::strong_count(&song), alone, "reader threads still hold the song");
```

- [ ] **Step 2: Run them:** `cargo test --release player::` fails to compile: `read_ahead` is missing.

- [ ] **Step 3: Write `Pages`**

The thread keeps the name `engine-reader` and `raise_thread_priority`. It sends pages through a channel of `PAGES_AHEAD` and takes used ones back through a second one. It looks at `stop` before each page and ends when a send fails; dropping `Pages` sets `stop` and closes both. `finish` sets `stop`, takes the pages still coming, joins the thread and starts from its readers. For each track in the pages not played to the end, the first `starts` counts, and the reader goes on from there with `next_before` to the next entry's tick.

- [ ] **Step 4: Move the engine over**

- `next_tick`: `let t = pages.next_tick()`, then the note-offs before it, as in Task 1.
- After the note-offs, `process_part` plays entries while their tick is `tick`, going on to the next page when one ends. It stops between two entries when `batch` has `most` messages. `copies` comes from `track_copies[entry.track]`.
- A note entry goes through today's `run!` (all 16 at once with `interval_us == 0`, else note by note), its note-offs through `Offs::push_run`.
- `Decoder::apply` uses `restart`, and `read_ahead` if `reader`. Around the parallel engine: `enter_parallel` takes `pages.finish()` and each track's `peek_tick`, `leave_parallel` makes new `Pages::here`, and the decoder calls `read_ahead` after it.
- `bench_engine`: `ENGINE_PIPE` calls `read_ahead`. The other options stay.

- [ ] **Step 5: Check:** all tests pass; hash check. The speed can still be off at this point, so only note it down.

- [ ] **Step 6: Commit:** "The engine plays from pages, made ahead by the reader thread"

---

### Task 4: One loop per slice

**Files:** Modify `src/player.rs` (`Engine`, `Decoder::run`, `bench_engine`, tests).

**Interfaces:**
- Consumes: `Engine` from Task 3.
- Produces:

```rust
/// Where `Engine::play` stops: before the first tick at or after `us`, after the tick that
/// brings the batch to `msgs`, and inside a tick that brings it to `part`.
struct Until { us: u64, msgs: usize, part: usize }
/// Play what is due. The next tick is always played, whatever `until.us` says. A tick carried
/// on, or left unfinished, is the last. `time` gives a tick's time and length (us); `visit`
/// gets each tick's time, where its messages end in `batch`, and whether it is finished.
fn play(&mut self, until: Until, time: impl FnMut(u64) -> (u64, f32), batch: &mut Vec<u32>, visit: impl FnMut(u64, usize, bool));
```

- `process_part` becomes `play` with `Until { us: u64::MAX, msgs: 0, part: most }`.

- [ ] **Step 1: Write the failing test** `a_slice_is_its_ticks_played_one_by_one`

For `chord_song`, `runs_song` and `dense_song("slice", 5)`, intervals 0 and 800, with and without `read_ahead`, a tick lasting 100 µs, and each of `Until` (500 µs on, 8_192, `usize::MAX`), (500 µs on, 8_192, 1_000) and (`u64::MAX`, 64, 7), `us` counted from the slice's first tick. `one` is the song played with `process_part`, `all` with `play`:

```rust
assert!(all.msgs == one.msgs && all.sysex == one.sysex, "{name}");
assert_eq!(all.visits, one.visits); // (time, end in all messages, finished)
assert_eq!(all.counters, one.counters); // skipped, notes_played, peak_polyphony, polyphony
assert!(slice.visits.iter().skip(1).all(|v| v.0 < until.us));
```

- [ ] **Step 2: Run it:** fails to compile: `play` is missing.

- [ ] **Step 3: Write `play`** by turning `process_part`'s body into the loop over ticks. Keep the page, the position in it and the counters in locals for the length of the call.

- [ ] **Step 4: Use it in `Decoder::run` and `bench_engine`**

`Decoder::run`: `Until { us: (first_us + span).min(now_us.saturating_add(ahead).saturating_add(1)), msgs: MAX_SLICE_MSGS, part: MAX_PART_MSGS }`. These are the ticks today's loop takes. `visit` adds to `slice.ticks` (finished ones) and, with `timed`, to `slice.times`. `bench_engine` plays slices of `MAX_SLICE_MSGS` the same way, except for the hash without `ENGINE_EXACT`, which sorts each tick's note-offs and so stays tick by tick.

- [ ] **Step 5: Check**

All tests pass; hash check; speed check, also once without `ENGINE_PIPE`. With the reader on, `gold2a` and `gold2b` reach at least 80 M notes/s at interval 0 and 120 M at 960000000. Every other song is no slower. **If not, stop and report.**

- [ ] **Step 6: Commit:** "A slice is played in one loop instead of a call per tick"

---

### Task 5: A quarter of the time kept for sending

**Files:** Modify `src/player.rs` (`Skipper::regulate`, tests).

**Interfaces:** Produces `Skipper::SENDING_LEAST: f32 = 0.25`. No signature changes.

- [ ] **Step 1: Write the failing test** `decoding_leaves_a_quarter_of_the_time_for_sending`

A million notes/s over 1,000 keys. The plan is 0.9 s of each second; at 900 ns a note decoding would take all of it. A quarter of the plan sends 112,500 notes/s: one every 8.9 ms per key.

```rust
let ask = |s: &mut Skipper| for slot in 0..1000 { for _ in 0..5 { s.note_on(slot, 0, Some(1), 0); } };
let run = |engine_ns| {
    let mut s = Skipper::new(0, true);
    ask(&mut s);
    s.regulate(0, s.window_start + Duration::from_millis(5), Costs { synth_ns: 1000.0, engine_ns, msgs_per_note: 2.0, speed: 1.0 });
    s.interval_us
};
assert!((8_700..9_100).contains(&run(900.0)), "{}", run(900.0));
assert_eq!(run(5_000.0), run(900.0)); // however slow decoding is
// Up to three quarters nothing changes: 0.9 - 0.45 s send 225,000 notes/s.
assert!((4_350..4_550).contains(&run(450.0)), "{}", run(450.0));
```

- [ ] **Step 2: Run it:** `cargo test --release decoding_leaves` fails: the interval is 500000.

- [ ] **Step 3: Change `budget_ns`** to `(plan - asked * costs.engine_ns).max(plan * Self::SENDING_LEAST)` with `plan = 1e9 * Self::UTILIZATION * self.gain`. Say in its comment that decoding runs on a thread of its own.

- [ ] **Step 4: Check:** all tests pass. Then gold2's ending with the silent synth (loading takes over a minute, run it in the background):

`D:\kim-scratch\pages\kimrashi.exe --play "D:\Black MIDI\Not my MIDIs\gold2.zip" --from 1:05 --dll D:\kim-scratch\dense\silent_synth.dll --json`

Every line has `nps - skipped_nps` of at least 100,000. **If not, stop and report.**

- [ ] **Step 5: Commit:** "Decoding no longer takes the time for sending away"

---

### Task 6: Compare with the multi-threaded engine, and remove it if it is beaten

**Files:** if removed, delete `src/player/par.rs`; modify `src/player.rs`, `src/player/pages.rs`.

**Interfaces:** Consumes `Engine::play`. Produces nothing new.

- [ ] **Step 1: Measure**

The densest 10 seconds of `nuker3f3` and `funky` (find them with `--analyze`, set `ENGINE_FROM_S` and `ENGINE_STOP_S` in `-Env`) and all of `nuker2`, at intervals 0 and 960000000: the new build with `-Env @{ENGINE_PIPE=1}`, today's with `ENGINE_THREADS` 4 and 8, each with `ENGINE_WINDOW_TICKS` 6 (its default) and 25. All with `-SpeedCores 0xFF555`, so that 8 threads have a core each. One run each; three where the two are within 20% of each other.

(Measured while planning, whole songs, interval 0: funky 53 with 4 threads against 199 with the reader; nuker2 32 to 41 with 4 and 20 with 8 against 140.)

- [ ] **Step 2: Decide by the numbers**

- The new engine is at least as fast as the best of the four in every row: go on with Step 3.
- Otherwise the multi-threaded engine stays as it is. Skip Step 3 and put the table in the report.

- [ ] **Step 3: Remove it**

`par.rs`, `ModeSwitch` and its constants, `engine_threads`, `KIM_ENGINE_THREADS`, `SWITCH_MOST_PENDING`, `Decoder::{threads, mode, ends}`, `Engine::{par, off_count, enter_parallel, leave_parallel, pending_offs, process_window}`, `Offs::pending`, `Pages::finish`, `ENGINE_THREADS`, `ENGINE_WINDOW_TICKS` and the sorted hash in `bench_engine`, and the tests that only cover these. `the_engine_reading_on_a_thread_of_its_own_sends_exactly_the_same` stays without its toggling, `notes_past_32_bits_of_ticks_play_in_time` without "parallel". `engine-parallel-design.md` in the root is the user's and stays.

- [ ] **Step 4: Check:** all tests pass; hash check; `rg "parallel|ModeSwitch" src/player.rs` finds only `into_par_iter` and prose about seeking.

- [ ] **Step 5: Commit:** "One engine for every song: the multi-threaded one is gone"

---

### Task 7: The whole player

**Files:** none, unless a check fails.

- [ ] **Step 1: An ordinary song.** `The Nuker 2 - Final 1.mid` from 0:00 to 0:30 and `Black Rose Apostle.mid` from 0:00 to 0:30, silent synth, `--json`, both builds in turn, twice each. Note CPU time (`TotalProcessorTime`), the largest `lag_ms` and the peak working set (`[long]`, it can pass 2 GB). Pass: CPU time and lag no higher than today's by more than the difference between two runs of the same build; memory at most 30 MB higher.
- [ ] **Step 2: gold2 from 1:05,** with skipping and with `--no-skip`: note how late the ending is, both builds.
- [ ] **Step 3: Hand over.** Report the numbers next to today's, and ask the user to listen to gold2's ending, Hypernova and an ordinary song with SVMS. Merge to `main` only after their yes.
