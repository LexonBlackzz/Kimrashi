# Loading giant tracks in pieces: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A giant track is packed by all cores instead of one, so gold2 loads in under 25 s (40 today) and The Nuker 4 F2A in under 20 s (65 today).

**Architecture:** One thread walks a giant track and cuts it every million events. With each cut go the tick, the running status and how many notes are held per key. Other threads pack the pieces independently. A joiner puts them back in order and gives the notes held across a cut their lengths. The result is one track with the same records as today.

**Tech Stack:** Rust, `rayon`, `crossbeam-channel`, `std::thread::scope`. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-25-playback-and-loading-design.md`, part 2.

## What was measured for this plan

On efficiency cores at idle priority (a game was open, so nothing was timed on the fast cores):

| | Speed |
|---|---|
| Our 7z reader unpacking gold2, one core | 3.7 GB/s |
| Our xz reader unpacking the F2A, four cores | 1.2 GB/s |
| `walk_raw_track` plus counting held notes, gold2, one core | 0.82 GB/s |
| A leaner walker written for the purpose (`cut_bench.rs`), four songs, one core | 0.76 to 0.92 GB/s |

- **Unpacking is not gold2's limit** (step 1 of the design answered). Looking for cuts is: at about twice that speed on a fast core, 16.7 GB take roughly 10 s, and the F2A's 22 GB 13 s.
- The F2A's unpacking takes many cores at once, the same ones that pack the pieces. Whether both fit in 20 s shows in Task 5.
- A walker of its own gains nothing, so the cutter uses `walk_raw_track`. Odd files are then read exactly as today.
- gold2's giant tracks are up to 4 GB each. F2A has 23 tracks over 32 MB, 14 of them over 512 MB.

## Where this differs from the design

1. **The workers find the note-offs that belong to earlier pieces, not the cutter.** They know how many notes were held, so the first note-offs of a key are not theirs. That keeps the cutter, which everything waits for, as small as it can be.
2. **Pieces are packed by threads of their own, which never wait for anything but work.** The rule "a cutter too far ahead packs a piece itself" is then not needed: the cutter can simply wait.
3. **Tracks of 32 to 256 MB in an archive are not cut.** They are packed whole, several at a time, as today. Only bigger ones hold up the thread that unpacks.

## Global Constraints

- The same records as today: (tick, record) of every track, tempos, end tick, note count, channels, key range. Only a note that is ended early because too much waits behind it (`MAX_PENDING`, 16 M events) may end up to one piece later than today, and SysEx that today is dropped because over 64 MB of it wait behind one note is kept.
- No file loads slower: best of three at least 97% of today's speed, or within 0.05 s.
- Packed size at most 1% larger. Peak memory while loading at most 10% higher, except archives with tracks over 256 MB, which may use 256 MB more.
- Files split by channel today stay split by channel (Hypernova).
- Under 4 threads nothing is cut.
- Where the cuts are depends only on the track, never on timing, so two equal tracks still share one chunk list.
- Timings only when neither `RobloxPlayerBeta` nor `javaw` runs. Every script checks that before each run and stops.
- A step that fails its check stops the work: report the numbers.
- No `Co-Authored-By` lines. Work on branch `loading-in-pieces`. Merge and push only when the user says so.

## Review Focus

1. **Cancelling, or closing the program, in the middle of a giant track:** loading ends at once and leaves no threads behind. Test in Task 3.
2. **A giant track that is cut off or damaged:** the same error as today, never a hang. Tests in Tasks 2 and 3.
3. **A note that is never released at the start of a giant track:** memory stays within today's limit, and later notes keep their lengths. Test in Task 2.
4. **Several giant tracks at once (F3 has eight), and equal ones:** no deadlock, also when notes are held in all of them, and equal tracks are stored once. Tests in Task 3.
5. **Weak machines:** with 4 threads and little memory, loading is no slower and takes no more than allowed. Checked in Task 4.

---

### Task 1: The walker can start and stop anywhere

**Files:** Modify `src/parser.rs`. Create `D:\kim-scratch\dense\load.ps1`.

**Interfaces:** Produces:
- `struct WalkState { tick: u64, running: u8 }` (`Clone, Copy, Default, PartialEq, Debug`)
- `fn walk_raw_track<R: Read>(input: &mut Input<R>, at: &mut WalkState, f: impl FnMut(u64, RawEvent<'_>) -> bool) -> Result<bool, ParseError>`: goes on from `at` until `f` returns false (`Ok(false)`, standing right after that event) or the track is over (`Ok(true)`).
- `RawEvent::Skipped(usize)`: every event that is dropped (text, other metas, empty or oversized SysEx) and its payload's length, so that the caller can count them.
- `fn Input::remaining(&self) -> usize`: the track's bytes not walked yet.

- [ ] **Step 1: Baseline.** `load.ps1 -Exe -Songs -Runs` prints load time (from `loaded … in … s`), peak working set and packed size, one run at a time. Run it with `D:\kim-scratch\pages\t7.exe` on the seven files of the comparison (Hypernova, M.U.L.E., Nuker 2, DYHTM Community Merge, Nuker 3 Community Merge, F3, gold2's end), Nuker 4 (7z), Funky Stars (7z), gold2 and the F2A; three runs each, one for the last two. Save as `load_before.txt`.
- [ ] **Step 2: Failing test** `a_walk_stopped_anywhere_goes_on_where_it_was`: for 100 random tracks, windows of 16 bytes and 1 MB, and stops every 1, 2, 7 and 100 events:
  - the events of all parts together equal those of one walk, and so do the final `WalkState` and tick;
  - a new walk of `raw[raw.len() - remaining..]` from the state at a stop gives the rest.
- [ ] **Step 3: Implement.** The three callers pass `&mut WalkState::default()` and return `true`.
- [ ] **Step 4: Check.** All tests pass. `load.ps1` on the comparison's seven: no slower. (`pack_track_split` once lost 50% when the compiler folded code into this closure: if one is slower, look there first.)
- [ ] **Step 5: Commit** "The track walker can stop and go on anywhere"

---

### Task 2: Cutting, packing a piece, joining

**Files:** Create `src/parser/cut.rs` (`mod cut;` in `src/parser.rs`), with its tests.

**Interfaces:**
- Consumes: Task 1; `Sequencer`, `Packer`, `Pending`, `Dedup`, `PackedTrack`.
- Produces:
  - `const PIECE_EVENTS: u32 = 1 << 20` (about 4 MB), `const SLOTS: usize = 16 * 256`
  - `struct Cut { at: WalkState, held: Box<[u32; SLOTS]>, ended: Vec<(u16, u32)> }`: the start of a piece. `ended`: how many of a key's oldest notes end right here because too much waits behind them. `held`: notes still open per channel and key, without those.
  - `Cutter::new(piece_events: u32, most_waiting: u64)`, `Cutter::next<R: Read>(&mut self, input: &mut Input<R>) -> Result<(Cut, bool), ParseError>`: walks one piece; true if the track ends with it.
  - `fn pack_piece<R: Read>(input: &mut Input<R>, cut: Cut, vel_levels: u8, scratch: &mut Scratch, dedup: &Dedup) -> Result<Piece, ParseError>`
  - `Joiner::new(dedup: &Dedup, vel_levels: u8, data: &mut Vec<u8>)`, `add(&mut self, piece: Piece)` (in order), `note_count(&self) -> u64`, `finish(self) -> PackedTrack`

**How it works** (what the signatures don't say):
- **Cutter.** Per key it only counts note-ons (`opens`) and the note-offs that end one (`closes`, never more than `opens`). Held is the difference. It keeps `opens` as it was at earlier cuts, with the number of events queued by then. Once more than `most_waiting` have been queued since a cut, notes opened before it that are still held (`opens` then − `closes` now) go to `ended` and count as closed.
- **Long payloads** (SysEx, text) count as one more event per 16 bytes, for the size of a piece and, if kept, for what waits. A piece is then at most about 20 MB plus one payload, and waiting SysEx is bounded like waiting notes.
- **Piece.** The first `held` note-offs of a key are not this piece's: they go to a list (key, tick). Everything else goes through a `Sequencer` as today. The first record written is kept aside, and the writer goes on as if it had been written. After it, the running velocity and length count as unknown unless that record set them. What still waits at the end (from the first open note on) is handed back with its SysEx payloads.
- **Joiner.** A queue of pieces, and per key the open notes in them, oldest first. Adding a piece: close `ended` at its first tick, then its foreign note-offs in order, then add its own open notes. Write out pieces from the front for as long as nothing in them is open: the first record with everything spelled out, as a chunk of its own; the piece's chunks; what waited. `finish` writes the rest as never released.

- [ ] **Step 1: Failing tests**, with `in_pieces(raw, piece_events, window, most_waiting) -> Result<PackedTrack, ParseError>` doing it all on one thread:
  - `a_track_in_pieces_is_the_track_in_one`: 300 random tracks, pieces of 1, 2, 3, 7, 50 and 1,000 events, windows of 16 bytes and 1 MB. Records, tempos, end tick, note count, key range and channels equal those of `pack_track`. Also for a track with keys above 127 and one velocity level.
  - `notes_held_over_many_pieces_keep_their_lengths`: four notes on one key, started in different pieces and released ten pieces later, one never released, with a SysEx and a tempo change right at a cut. Lengths are exact.
  - `a_damaged_track_fails_the_same_in_pieces`: every prefix of a 200-event track, and one with status 0xF5: the same error text as `pack_track`, or the same records.
  - `what_waits_behind_a_stuck_note_stays_bounded`: `most_waiting` 100, pieces of 10; one note never released, then 5,000 others. Never more than 120 events wait in the joiner. The stuck note ends after 100 to 120 events. A later note on its key gets its own length.
  - `long_payloads_make_short_pieces`: 100 SysEx of 1,600 bytes, pieces of 1,000 events: at least 10 pieces, same records.
  - `the_same_track_is_cut_the_same`: packed twice, equal chunk lists.
- [ ] **Step 2: Run them:** they fail because `cut` doesn't exist.
- [ ] **Step 3: Implement.** `Packer` gets `fn forget(&mut self, last_tick: u64)`: running status 0, velocity 0xFF, length `u32::MAX`, none of which a record can have.
- [ ] **Step 4: Check.** All tests pass. Packing the biggest tracks of Nuker 2, F3 and Hypernova in pieces of `PIECE_EVENTS` stores at most 1% more bytes than in one, and the joiner writes under 10% of the records (print both in an ignored test).
- [ ] **Step 5: Commit** "A track can be packed in pieces and joined"

---

### Task 3: Threads that pack pieces

**Files:** Modify `src/parser/cut.rs`, `src/parser.rs` (`ByteBudget::new(limit: u64)`; the limit was a constant).

**Interfaces:** Produces:
- `enum PieceBytes<'a> { File { file: &'a File, offset: u64, progress: &'a Progress }, Held }`: whether workers read a piece from the file again, or get the bytes the cutter kept.
- `struct Crew<'a>`, `fn with_crew<T>(threads: usize, budget: &ByteBudget, vel_levels: u8, dedup: &Dedup, live: &Progress, f: impl FnOnce(&Crew) -> T) -> T`: the threads start with the first piece and end with `f`.
- `Crew::pack<R: Read>(&self, input: &mut Input<R>, bytes: PieceBytes) -> Result<PackedTrack, ParseError>`: the calling thread is the cutter; returns when the track is joined.

**How it works:**
- One queue of pieces for all tracks. A worker packs one, puts it with its track, and joins what is next in order if no other worker is doing that.
- A piece counts in `budget` with its raw bytes from the cut until `Joiner::add` has taken it, not only until it is packed. That bounds the bytes kept and the packed pieces that wait their turn. The cutter waits for the budget; workers never do, so the piece everyone waits for always gets done.
- It must not count any longer than that. A piece the joiner keeps because a note in it is still held would block the budget, and with a few such tracks nothing would go on. What the joiner keeps is bounded by `MAX_PENDING` per track, as today.
- The first error of a track (a read that fails, a cancel, damage) stops that track: its queued pieces are dropped, and `pack` returns the error.

- [ ] **Step 1: Failing tests:**
  - `pieces_packed_by_a_crew_give_the_same_tracks`: 40 random tracks from 4 threads at once through a crew of 3, pieces of 20 events, a budget of a single piece, both kinds of `PieceBytes`. Every track starts with a note that is held to its end, and two tracks are equal. Same records, and the equal ones have equal chunk lists. Done within 10 s (a deadlock fails instead of hanging).
  - `a_failed_track_leaves_the_crew_working`: a source that fails halfway: `pack` returns that error, the budget is free again, and the next track packs.
  - `cancelling_ends_a_cut_track`: `Progress::cancel` during a track from a slow source: `pack` returns within 100 ms, and `with_crew` ends its threads.
- [ ] **Step 2: Run them, implement, run all tests.**
- [ ] **Step 3: Commit** "Pieces of giant tracks are packed by a crew of threads"

---

### Task 4: Files on disk

**Files:** Modify `src/parser.rs` (`open_and_parse`).

A track is cut if there are at least 4 threads, it has at least `SPLIT_MIN` bytes (32 MB), more than `file_bytes / (2 * threads)`, and isn't split by channel. The crew has as many threads as rayon, and a budget of 256 MB of its own (nothing of it is held in memory; it only limits how far the cutters run ahead). Workers count progress; the cutter reads with a `Progress` nobody sees.

- [ ] **Step 1: Failing test:** `file_stream_and_big_tracks_load_the_same` also loads the file with every track cut (an inner `open_and_parse_with(path, vel_levels, cut_min: usize, piece_events: u32, progress)`), and the bytes counted equal the file's.
- [ ] **Step 2: Implement, all tests.**
- [ ] **Step 3: Check the songs.** `check.ps1 -Compare` on Nuker 2, F3, Hypernova and Black Rose Apostle: 0 differ.
- [ ] **Step 4: Check loading.** `load.ps1` on the comparison's seven, old and new in turn, three runs. Pass: Nuker 2 and F3 at least twice as fast; the others, memory and packed size within the constraints. Then F3 with `RAYON_NUM_THREADS=4` on four efficiency cores: no slower, memory within 10%.
- [ ] **Step 5: Commit** "Giant tracks of a file are loaded by all cores"

---

### Task 5: Archives

**Files:** Modify `src/parser.rs` (`parse_stream_with`).

A track over `POOLED_MAX` goes to the crew if there are at least 4 threads. The reading thread only unpacks it: 1 MB blocks through a channel of 8, handed back for reuse. A thread of its own is the cutter. It reads them through a small `Read` type (like `RarEntry` in `archive.rs`) that also keeps the bytes of the piece being cut (`PieceBytes::Held`). The crew shares the budget the smaller tracks already have (256 MB), and piece buffers are handed back for reuse.

Today the pool closes that budget as soon as it is done, which would stop a cutter still at work. So it is closed on an error only, by the pool or the crew, and then the reading thread stops too.

- [ ] **Step 1: Failing test:** the stream part of `file_stream_and_big_tracks_load_the_same` runs with pieces of 1, 50 and 1,000 events too. New: `a_giant_track_between_small_ones_loads_in_order`, five tracks of which the second and the last are cut, from a slow source, with a budget smaller than a track (`parse_stream_with` gets the budget and the piece size as parameters).
- [ ] **Step 2: Implement, all tests.**
- [ ] **Step 3: Check the songs.** Whole-song hash (`--engine`, `ENGINE_HASH`, `ENGINE_PIPE`) of gold2 and the F2A, `t7.exe` against new: equal. `check.ps1 -Compare` on Nuker 4 and Funky Stars: 0 differ.
- [ ] **Step 4: Check loading.** gold2 under 25 s, the F2A under 20 s, at most 256 MB more memory. Nuker 4 and Funky Stars no slower.
- [ ] **Step 5: Commit** "Giant tracks of an archive are loaded by all cores"

---

### Task 6: Two displays that mislead

**Files:** Modify `src/parser.rs` (`Progress`), `src/parser/cut.rs`, `src/player.rs` (`StatsAcc`, `SchedStats`, the CSV), `src/ui.rs`.

- **Loading window:** "MIDI parsed" counts only finished tracks. New `Progress::live_bytes`, kept like `live_notes` for the giant tracks under way, and added in `loading_details`. Each track takes its share out again when it is done.
- **Overlay:** "ns/msg" includes waiting for a synth whose queue is full (with SVMS that was 60% of it). A slice has at most about 8,192 messages, so a call of over 1 ms has waited. `StatsAcc::call(&mut self, msgs: usize, time: Duration)` takes the price from the calls of up to 1 ms, and counts what longer ones take beyond it as waiting. Shown as `9 ns/msg, waiting 60%`. `synth_ns_per_msg` in the CSV stays as it is; `synth_wait_pct` is a new last column. The skipper's own price (`regulate`) is not touched.

- [ ] **Step 1: Failing tests:** `waiting_for_the_synth_is_not_its_price`: 1,000 calls of 1,000 messages at 10 µs and one of 50 ms: 10 ns per message, 50 ms waited; only long calls: the price is their average and nothing is waiting. `bytes_of_a_track_under_way_are_counted`: during a cut track `live_bytes` grows, and afterwards `midi_bytes` alone has the total.
- [ ] **Step 2: Implement, all tests, look at both** (gold2 loading, then playing).
- [ ] **Step 3: Commit** "Loading speed counts the track under way, and waiting for the synth is shown"

---

### Task 7: The whole thing

- [ ] **Step 1:** `load.ps1`, old against new, all eleven songs; the full `check.ps1 -Compare` (48 checks), and `speed.ps1` on gold2a, Hypernova and Nuker 2: 0 differ, playback no slower.
- [ ] **Step 2:** Cancel gold2 in the window after 5 s, load it again, then load another song while it loads. No threads left behind, memory back to normal.
- [ ] **Step 3:** Bring the design up to date, with the results. One fresh reviewer for the whole branch, then one round of fixes.
- [ ] **Step 4:** Hand over: old and new load times, and ask the user to load their own songs. Merge only after their yes.

## Not in this plan

**Cutting on several cores.** The cutter is what limits gold2 (about 10 s). It could be split too: guess where events begin at several places, walk from all of them at once, and check afterwards that each guess fits the piece before it. That might bring gold2 to about 5 s, but it is the riskiest part by far, and everything above is needed for it anyway. `Cut` stays as it is, so it can be added later.
