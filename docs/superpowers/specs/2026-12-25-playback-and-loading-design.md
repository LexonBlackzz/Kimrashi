# Faster playback engine and faster loading of giant tracks

Status: approved on 2026-12-25, and both parts are built. Plans:
`docs/superpowers/plans/2026-12-25-playback-pages.md` and
`docs/superpowers/plans/2026-12-25-loading-in-pieces.md`.

## Intent

Kimrashi should be incredibly fast and stay memory-efficient. Two places fall short today:

- **Playback.** gold2's ending has a new tick almost every note (about 1.4 notes per tick). The
  engine gets through 30-35 M notes/s there, the song asks for up to 439 M. The player stops with
  about 20% of the notes reached, and with skipping on the last 12 seconds are nearly silent.
- **Loading.** A giant track is packed by one core. gold2 takes 74 s, The Nuker 4 F2A (20.4 GiB) 65 s
  although unpacking its `.xz` takes 4.7 s, The Nuker 3 F3 3.0 s and The
  Nuker 2 1.1 s, while most of the CPU waits.

The idea for both came from sharkmidi's `despair` branch: get everything in order ahead of time, then
only walk it. It does that for the whole song at once, which takes 2-19x our memory. We do it for the
next stretch only.

## Goals

- gold2's ending is audible with skipping on, and at most a few seconds late.
- At the same skipping interval, every song sends exactly the same messages as today. None gets slower.
- Giant tracks load on all cores: gold2 in 10-20 s, Nuker 4 F2A in 10-15 s, F3 in 1-1.5 s, Nuker 2 in about 0.5 s
  (estimates).
- Memory stays where it is, but for the small fixed amounts named below.

## Non-goals

- Matching `despair`'s raw playback speed (198-298 M notes/s on gold2's ending). It does not skip,
  merge or count notes; we do.
- Keeping up with gold2's last second (439 M notes/s).
- Making the player wait for an engine that is still behind when the song ends.
- Changing the packed format, the skipping rules, the synth side, or how notes are drawn.
- Loading files faster that have no giant track. We already load those in 0.3-0.9 s.

## Anti-goals

- Memory that grows with the song. The packed store stays as it is.
- A faster gold2 paid for by slower chord-heavy songs (Hypernova, the Nukers).
- More engine modes than today.

## Decided by the user

- Both parts get rewritten around the same idea, chunks prepared ahead by other threads.
- Playback first, then loading, as separate changes, so that a fault can be traced to one of them.
- Normal songs must not pay for extreme ones.

## Measurements behind this

i5-13600KF. Throwaway benchmarks, kept in `D:\kim-scratch\dense` (`playback_bench.rs`,
`cut_bench.rs`). M notes/s, nothing skipped / skipping at 2 ms. All methods sent the same messages.

| | gold2's ending | Hypernova |
|---|---|---|
| Today's queue (reading not included) | 65 / 126 | 139 / 606 |
| Notes and note-offs laid out ahead, reading included | 170 / 181 | 114 / 139 |
| **Notes laid out ahead, a slot per tick for note-offs, reading included** | **118 / 240** | **123 / 190-270** |

The real engine is well below "today's queue" in the benchmark: 30-35 on gold2's ending and 67-87 on
Hypernova. It does more per tick, and its reader works tick by tick.

Finding places to cut a track, on one core and keeping track of the notes held at each: 1.7-2.5 GB/s.
At most 7,449 notes were held at any cut (Nuker 2).

## Part 1: playback

### Approaches

1. **Lay out the next notes ahead, keep note-offs in a slot per tick (chosen, my call).** Best with
   skipping on, which is when it matters. The order of messages stays exactly today's.
2. Lay out note-offs ahead as well. This is what I had proposed. It wins only on gold2's ending with
   skipping off, where a synth would have to take over 200 M messages/s. It prepares note-offs for
   notes that are then skipped, and loses on chord-heavy songs.
3. Sort the whole song at load, as `despair` does. Fastest to play, but gold2 would need about 11 GB,
   and 23 GB while loading.

### Pages

A **page** is the next stretch of the song, in order, ready to walk:

- **Runs**: notes at one tick with the same channel, velocity and length are one entry (tick,
  length, channel, velocity, count) plus one byte per key. Controllers and SysEx are entries too.
- Entries are ordered by tick, then track, then place in the track: today's order.
- A page covers at most 16,384 ticks and about 64,000 notes. A single tick with more notes than that
  (DYHTM has one of 92 M) takes several pages, marked as carrying on the same tick.

The reader thread (`src/player/pipe.rs`, which reads tick by tick today) makes the pages:

1. Take the tracks that have something before the page's end, in track order.
2. Read each of them up to the page's end in one go.
3. Put the runs in tick order by counting. With only one track involved they already are.

The page's length in ticks follows from how dense the last page was. If a page still gets more than
twice its notes, the reader puts the tracks back where they were (a `TrackReader` is 32 bytes to copy)
and tries half the ticks. After a seek the first page is short, so that sound starts as soon as now.

Up to 8 pages wait at a time: 10-15 MB in the densest songs, 30 MB at the very most, and far less in
normal ones. Their buffers are reused.

Machines with fewer than 4 cores have no reader thread today. There the engine makes the same pages
itself, with 4,000 notes at most, so only one way of reading is left.

### Note-offs

Note-offs leave the queue they share with the tracks (`RadixHeap<Due>`) for a ring with a slot per
tick for the next 16,384 ticks, and a bit per slot that says whether it holds any. Finding the next
one is looking for the next set bit. Those further away wait in a `RadixHeap` and move into the ring
as it advances.

- Note-offs of one tick keep the order they were scheduled in, as today. What comes from the far heap
  was scheduled first, so it has to enter a slot before anything new can.
- The far heap may only be looked at through `min_key_below`. A plain `min_key` moves it past ticks
  that can still be added. My first benchmark crashed on exactly that.
- Runs keep sharing one entry (`OffRun`), as do runs that end together (`RUNS_MOST`). DYHTM lets go
  of 92 M notes on one tick.
- The ring takes about 150 KB, whatever the song. Its entries are as many as in the queue today.

### Walking

The engine takes everything due in a slice in one loop, not one call per tick. For each tick: its
note-offs, its entries, then the note-offs of zero-length notes. It works out a tick's time only when
the tick changes. Unchanged: the skipper's rules, `regulate` once per slice, the slice limits (500 µs
of song, 8,192 messages), one timestamp for all parts of a divided tick, and the counters after each
slice.

### Keeping the ending audible

`Skipper::regulate` takes the time for decoding off the time for sending. From about 100 M notes/s
nothing is left, and it falls to its floor of 2,000 notes/s. But decoding and sending are on different
threads. **Sending always gets a third of the time decoding takes, up to a quarter of the planned
time** (my call), however far the budget was cut for lag. So on time this changes what is sent only
where decoding would take more than three quarters of the time; with lag, from less than that.

### What goes away

- Reading the tracks tick by tick, in the serial engine and in the reader thread.
- The multi-threaded engine (`src/player/par.rs`) and `ModeSwitch`, **only if** the new engine is at
  least as fast in the dense parts of The Nuker 3 and Funky Stars, against 4 and 8 threads. Otherwise
  they stay as they are, for the songs where they win.

Until that is decided the multi-threaded engine keeps working. Going into it takes the note-offs out of
the ring, and the reader hands back where each track stands (`Pipe::finish`): it keeps the tracks'
positions from the start of a page and reads on to the engine's tick.

### Different from what I said before

I had said this would only run once the engine falls behind. Since it sends the same messages in the
same order, it replaces the reader for every song. That leaves fewer modes and nothing to switch in
the middle of a song. The checks below include an ordinary song for this reason.

### Steps and checks

| Step | What | Passes when |
|---|---|---|
| 1 | Note-off ring in today's engine | Same messages, no file slower |
| 2 | Pages and the new walk | Same messages; gold2's ending at least 80 M notes/s, 120 M skipping; no file slower |
| 3 | A quarter of the time kept for sending | With the silent synth, gold2 plays at least 100,000 notes in every second of its ending |
| 4 | Compare with `par.rs`, remove it if beaten | See above |

A step that fails its check stops the work, and I come back with the numbers.

**How it went (2026-12-25).** Steps 1, 2 and 4 passed; the multi-threaded engine is gone. Step 3's
check could not be met: only 23 keys play in gold2's ending, and the skipper's 100 µs minimum per key
caps them. The least sent in a second is 67,000 to 77,000 notes, against about 1,000 before. Pages hold
16,384 notes, not 65,536: they stay in the cache, which is faster. A page looks only at the tracks that
play soon: Funky Stars has 64,577 of them.

- **Same messages** means the same hash with `ENGINE_HASH` and `ENGINE_EXACT`, at intervals 0 and
  2,000 µs, on both gold2 samples, Hypernova, Nuker 2 and Black Rose Apostle. The existing random-song
  tests run through the new engine too. Those for a divided tick, a seek inside one, ticks past 2^32
  and the size of queued entries keep passing.
- **Rendering to a file** (`walk_song`) uses the same engine: its messages and times stay the same.
- **No file slower** is measured with `--engine` on those files, The Nuker 3 F3, The Nuker 4 and Funky
  Stars, old and new taking turns on the same cores.
- **Ordinary songs**: CPU time, lag and memory while playing one, old against new.
- **Whole player**: gold2 from 1:05 with a silent synth, skipping on and off.
- **By ear**: the user, with SVMS.

## Part 2: loading

### Approaches

1. **Cut giant tracks into pieces (chosen).** Works for any track and gives the same records as
   today.
2. Split by channel in more cases. Exists already (`pack_track_split`), but no help for gold2, whose
   sampled tracks use one channel, and limited by its busiest channel.
3. `despair`'s loader. Faster per core (3.2x on Nuker 2, 1.8x on Hypernova), but it does not pair
   notes or drop repeats, which is where our memory savings come from. It has the same limit of one
   core per track.

### Which tracks

- **Files:** a track over 32 MB that is bigger than one thread's share of the file (its size / the
  number of threads). **Files that are split by channel keep that** (Hypernova): drawing and seeking
  share out their work by track, and gain from it.
- **Archives:** a track over 256 MB. Smaller ones are read whole, checked for being a copy of an
  earlier one, and packed several at a time, as before.
- Nothing is cut with fewer than 4 threads.

### How

One thread, the **cutter**, walks the track's events and does nothing else with them. About every 1 MB
(262,144 events) it makes a cut, always between two events. With each piece goes what a worker needs to
start there: the tick, the running status, the tick of the last event that is kept, and how many notes
are held per channel and key.

Workers pair and pack the pieces as tracks are packed otherwise:

- **Notes held across a cut.** Note-offs go to the oldest open note of their key. So in each piece the
  first note-offs of a key, as many as were held at the cut, belong to earlier pieces. The worker only
  lists them.
- **A piece whose last notes are still held** keeps what waits behind the first of them.
- **Joining.** In order, each piece's list of note-offs gives the notes held in earlier pieces their
  ends. That looks at nothing but those notes, and takes 3 ms for all of F3. Once all notes of a piece
  have ended, any worker writes what waited in it.
- **The first record of a piece** spells out status, velocity and length. The pieces' chunk lists, one
  after another, are the track.

The result is one track with the same records as before. Playback, seeking and drawing don't notice.

Workers never wait for anything but work, so the piece that others wait for always gets done. Only
cutters wait, when they are too far ahead.

### Chunk borders

Not planned, and it changes how every song is stored: a passage that repeats often has no natural
chunk border and was cut at a fixed length. So the same passage was stored many times over, and pieces
never got back in step with each other. Now, past 512 bytes, more and more places will do as a border.
Songs take 11 to 68% less memory for it (gold2: 9% more, 3 MB), and play as fast.

### Memory while loading

- Files on disk: a worker reads its piece from the file itself. (Handing on what the cutter had read
  was tried: no faster, and more memory.)
- Archives: pieces wait within the limit there was before (`ByteBudget`, 256 MB), and up to 96 MB more
  between unpacking and cutting, for all giant tracks together: an `.xz` is unpacked in bursts.
- Notes held for very long: at most 16-17 M events wait behind an open note (`MAX_PENDING`), then it
  ends. That limit counts for a whole track, not per piece.

### Not copied after all

I had said I would borrow `despair`'s shortcut for repeated notes. In the cutter it was slower on three
of four files, so it is left out.

### Steps and checks

| Step | What | Passes when |
|---|---|---|
| 1 | Measure how fast our own 7z reader unpacks gold2 | A number; if it is under 1.7 GB/s, it is the next limit |
| 2 | Cutting, pairing across cuts, joining | Random tracks give the same records cut and uncut |
| 3 | Use it for files | Nuker 2 and F3 faster; the other files no slower |
| 4 | Use it for archives | gold2 under 25 s, The Nuker 4 F2A (`.mid.xz`) under 20 s |

- **Random tracks** (`random_track` in the parser's tests) are cut at every size from a few events up:
  notes held over several pieces, stuck notes, several notes held on one key, running status, tempo
  and SysEx around a cut, 256-key files, tracks that end too early.
- **Real files**: the seven files of the comparison plus gold2 and The Nuker 4 F2A, load time and peak memory, old against
  new. Every message of Nuker 2 and F3 has to hash the same as today.
- **Packed size** at most 1% larger. Peak memory while loading at most 10% higher, except archives
  with giant tracks, which may use up to 256 MB more.

### Result

Best of three on an i5-13600KF, files cached; peak memory is while loading. Old is the version with
part 1 only.

| | Load s, old | new | Peak MB, old | new | Packed MB, old | new |
|---|---|---|---|---|---|---|
| gold2 (7z) | 39.7 | 10.2 | 1106 | 1112 | 33 | 36 |
| The Nuker 4 F2A (xz) | 57.9 | 17.5 | 3065 | 2429 | 470 | 404 |
| The Nuker 4 (7z) | 8.4 | 5.1 | 895 | 987 | 72 | 62 |
| The Nuker 3 F3 | 2.7 | 1.5 | 260 | 271 | 219 | 182 |
| The Nuker 2 | 1.0 | 0.46 | 138 | 131 | 102 | 91 |
| Hypernova | 0.31 | 0.24 | 83-137 | 97-122 | 33 | 21 |
| The Nuker 3 Community Merge | 0.72 | 0.73 | 264 | 232 | 216 | 171 |
| DYHTM Community Merge (xz) | 5.1 | 5.1 | 816 | 749 | 269 | 220 |
| Funky Stars (7z) | 10.3 | 10.2 | 572 | 330 | 382 | 121 |
| Septette (7z, 17.7 B notes) | 43.0 | 43.0 | 400 | 383 | 44 | 26 |

- Every message is the same as before: eight songs at three skipping intervals, with and without the
  reader thread, and gold2 and the F2A whole.
- A reviewer compared 362 real files (4.16 billion notes) and tens of thousands of random and damaged
  tracks with the old loader: no song differs, nothing hangs.
- An archive of eight 288 MB tracks, the worst case for memory: 21 MB before, 140 MB now, and 268 MB
  with only four slow cores.
- F3 is 1.8x as fast; the plan asked for 2x. All cores are busy: at the speed of a file with over a
  thousand small tracks (3.2 GB/s), it would take 1.25 s.
- gold2 is limited by its cutter (1.65 GB/s on one core). Cutting on several cores would be the next
  step.

## Risks

- **The real engine may gain less than the benchmark.** It has more to do per note. The check after
  step 2 is there to find that out before anything is removed.
- **Chord-heavy songs** gain little and are the likeliest to get slower. They are in every check.
- **gold2 will probably still end late.** At 150 M notes/s the last note comes about 5 s late, and the
  player stops 3 s after the song's end, so the last notes may be cut. At 215 M/s it is about 2.4 s.
- **Notes held across cuts** are where a mistake would give wrong lengths. The random tests aim at
  that.

## Left to the builder

Exact layouts of pages and entries (including how repeated tracks are counted), page and piece sizes
within the limits above, how the cutter passes on the ends of held notes, names, and how the work is
divided into commits. Both projects are GPLv3. If code is taken from sharkmidi, and not just the idea,
the file says so.
