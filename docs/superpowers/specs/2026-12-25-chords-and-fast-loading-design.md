# Notes stored as chords, and loading on all cores

Status: approved on 2026-12-25 with the changed order within a tick, and built on the branch `loading-in-pieces`. What came
out differently is in the last section.
Replaces `2026-12-25-smaller-songs-in-memory-design.md` (zstd), which was never built.

## Intent

Kimrashi should be incredibly fast and incredibly efficient. The question was: what is the best way to
store a MIDI in memory, and the fastest way to load one, on one core or on all of them?

One idea answers most of both. Black MIDIs strike many notes at the same moment that share their channel,
velocity and length. Today every note is stored by itself. Stored together as one **chord**, they take
up to 19 times less memory, and there is less to write while loading.

## What it gives

Measured with throwaway tests (`D:\kim-scratch\shapes`) on an i5-13600KF.

**Memory** for notes, lists and chunk table, in MB:

| | Today | As chords |
|---|---|---|
| The Nuker 4 F2A | 404 | **22** |
| DYHTM | 221 | **94** |
| The Nuker 3 F3 | 180 | **35** |
| Nuker 3 Community Merge | 171 | **116** |
| Funky Stars | 121 | **71** |
| The Nuker 2 | 90 | **18** |
| The Nuker 4 | 62 | **3** |
| Septette | 26 | **15** |
| Hypernova | 21 | **19** |
| M.U.L.E. | 18 | **5** |
| Ouranos | 8 | **2** |
| gold2 | 36 | 54 (worse, see below) |

F3, The Nuker 2, Hypernova and M.U.L.E. were loaded on all cores. The others were converted on one core.
Cutting tracks for all cores adds up to a tenth: The Nuker 2 has 17.4 MB on one core and F3 has 32.

**Loading a plain .mid**, in seconds, with the file already in Windows' cache:

| | Today | All cores | One core |
|---|---|---|---|
| The Nuker 2 (1.1 GB) | 0.46 | **0.17** | 0.95 |
| The Nuker 3 F3 (4.2 GB) | 1.50 | **0.78** | not measured |
| Hypernova (0.5 GB) | 0.24 | **0.08** | 0.56 |
| M.U.L.E. (0.7 GB) | 0.23 | **0.09** | 0.66 |

On one core today's loader needs 3.8 s for The Nuker 2, and sharkmidi 1.2 s. In all these runs the
prototype gave exactly the notes of today's loader: channel, key, velocity, start and length.

Reading from Windows' cache tops out at about 21 GB/s here, so The Nuker 2 can't load in under 0.055 s. A
song that isn't in the cache yet comes from the SSD at 3.5 GB/s. Then the disk decides: 0.33 s.

**Archives.** The last column is an estimate. It was not tried as a whole, only its parts.

| | Today | Unpacking alone | Expected |
|---|---|---|---|
| DYHTM .xz | 5.2 | 2.0 | 2-2.5 |
| The Nuker 3 F3 .xz | 3.1 | 0.7 | about 1 |
| The Nuker 4 F2A .xz | 17.5 | 2.6 (4 blocks at once) | 4-6 |
| gold2 | 10.2 | 2.4 | 6-7 |
| The Nuker 4 .7z | 5.1 | 3.0 | 3.5-4 |
| Septette | 43 | most of it | as now |
| happy theme of DEATH (35 trillion notes) | 684 | | under a minute |

**Tempo changes** take 40 bytes each today. gold2 has 19.9 million of them: 795 MB, far more than its
notes. They fit in about 55 MB, so gold2 as a whole goes from 831 to about 110 MB.

## Goals

- Memory as in the table, at most a tenth more.
- The Nuker 2 loads in at most 0.2 s and F3 in at most 0.9 s. No song loads slower than today, and none
  needs more memory at its peak.
- Every song sends the same messages at the same time as today, but for their order within a tick (next section).
- Playing flat out and drawing are no slower than today.

## Non-goals

- zstd or anything else that has to be unpacked before playing.
- A smaller file on disk.
- Faster 7z unpacking.
- Making gold2's notes as small as today. That needs a trick only this file profits from.

## Anti-goals

- Results that depend on the number of cores or on luck: the same song always takes the same memory.
- Normal songs that pay for extreme ones, or small songs that get slower.
- A stutter while playing because the notes are harder to read.

## Decided by the user

- The whole song stays in memory.
- Normal songs must not pay for extreme ones.
- Trillion-note files are a bonus, not a goal.

## For the user to decide: the order within a tick

A chord has no order. So notes that **one track strikes at the same tick** are sent sorted: by channel, then
length, velocity and key, instead of the order they have in the file.

- When each note starts and ends does not change. Notes on the same key still end in the right order.
- Controllers and program changes stay where they are between the notes.
- It can only be heard when the synth runs out of voices in the middle of such a tick and has to drop some
  notes: they may be others than today.
- Today's loader already does a bit of this. It splits big tracks by channel.

Keeping the order was tried. It loses most of the gain.

## How a song is stored

A track is a list of chunk numbers, and equal chunks are stored once. That stays. What changes is the inside
of a chunk: a row of **moments**, each a wait and the chords struck then, or one other event. Identical tracks
still share one list, and the velocity setting still applies while loading.

### The bytes

- A moment starts with the ticks since the last one, as a number of 1 or more bytes, like in a MIDI file.
- Each chord starts with a byte: channel (4 bits), kind (3 bits), and whether another chord follows (1 bit).

| Kind | What follows |
|---|---|
| 0 | nothing: the same keys as its model |
| 1 | one key |
| 2 | a row of keys: the first, how many |
| 3 | a few keys: how many, each key |
| 4 | several rows: how many, then the first key and the count of each |
| 5 | a bitmap: its first and last byte (4 bits each), then the bytes |
| 6 | another event: status and data. SysEx: length and payload |
| 7 | something changes: a byte of flags, the new values, then the chord itself |

- The **model** of a chord is the one at the same place in the moment before, counted within its channel. If
  there is none, it is the channel's last chord. Velocity, length and copies are the model's, too, unless kind 7 changes them.
- Flags: velocity, length, copies (1 bit each). The number of copies is in the other 5 bits, or follows if it
  is over 30. **Copies** is how often each key is struck at once. No flag at all means the keys are 128 higher (for 256-key songs).
- Length is stored plus one. 0 means never released.
- Chords are sorted by channel, length (never released last) and velocity, then the one with the lowest key first.
  So the same music always gives the same bytes.

### Chunks

- A chunk starts and ends between two moments, and nothing in it refers to an earlier chunk.
- Where it ends depends on its contents: a hash of each moment decides, with a chance that grows with
  its size. The average is 512 bytes, the least 128, and over 1 KB the end comes quickly. (Smaller chunks
  didn't pay off.)
- The same hashes give the chunk its 128-bit key for finding equal ones. Chunks with equal keys are then
  compared byte by byte, so chance can't put wrong notes into a song.

### Reading

Today a `TrackReader` (32 bytes) can stop at any note and is copied freely: by the film, the seek index, the
velocity matrix and the export. A chord needs the ones before it, so the reader is split:

- A **position** (16 bytes: chunk, place in it, tick) is what gets kept and copied. The seek index is
  mostly these and gets smaller.
- A **decoder** holds the chords needed to read on. If it is already at the position, it just goes on.
  If not, it reads the chunk again from its start. By the speed below, that takes about 0.3 µs.
- Whoever reads keeps decoders for the tracks being read right now (`Maker::soon` in the player), not for
  all of them: songs have up to 65,535.
- Notes come out as chords: channel, velocity, length, copies and 128 bits of keys. The page maker turns
  them into the entries it makes today, so the engine stays as it is.

Reading a whole song straight through took 0.4-1.9 ns per note on one core (5-7 in gold2).

### Tempo changes

Each is stored as the ticks since the last one and the difference in tempo, both as short numbers. Every 64th
gets a marker with its tick, time and tempo. Looking up a time finds the marker by halving, then walks
at most 63 changes. Going forward it goes on from where it was, as today.

## How a song is loaded

### One piece, on one core

1. Read 256 KB at a time. Bigger reads are slower, they fall out of the CPU's cache.
2. Find the events: four at once with SSE2 where they are plain note events without a wait, else one by one.
   Every 64-bit CPU has SSE2, so there is nothing to detect.
3. Pair notes with their releases. Notes wait in a ring, and each channel and key knows its oldest and its
   newest open note. This is written without branches, since the CPU can't predict them.
4. When all notes of a moment have ended, and all before it, sort them into chords: a small table finds each
   note's chord, a counter per key counts copies, and SSE2 turns the counters into key bits.
5. Write the chords, end chunks, and keep each chunk once.

### A big track, on all cores

Tracks over 1 MB are cut every 512 KB, counted from the start of the track. Smaller ones are a piece as they are.

1. A thread takes the next piece and **guesses** where an event starts in it: the first place from which 100
   events in a row make sense. From there it goes to the next event with a wait, so notes struck together
   stay together. It finds where the next piece starts by the same rule.
2. It looks through the piece quickly: how many ticks, which running status, how many notes are held at the end
   for each key.
3. These looks are added up in order. That gives every piece its exact start. If a guess was wrong, the piece
   doesn't start where the last one ended, and its thread looks again from the right place. So a wrong guess
   costs time, never notes. (There was none in about 23,000 places.)
4. The same thread does the full work while the piece is still in its cache. Releases that belong to notes from
   earlier pieces are only listed.
5. Moments that can't be written yet because a note still rings are put aside as chords. Only
   moments with an open note in them are kept note by note.
6. In order, the listed releases end the oldest held notes. Whoever finds the last one a piece was waiting
   for finishes that piece.
7. The first and the last chunk of a piece are loose, because the cut was not chosen by contents. Loose ends of
   neighbours are read and written again as one. Without this, F3 would take about 5 MB more.

- Buffers are used again. Allocating for each piece made the prototype 2-3 times slower, because all
  threads wait for Windows' allocator.
- A note that is held while 16 million events follow on its track ends there, as today. This is counted
  in pieces, so it doesn't depend on timing.
- With one thread there is no guessing and no first look.

This replaces the packer, the split by channel and the cutter with its joiner. All songs take the same path.

### Archives

- **Build the xz library properly.** Under Visual Studio it doesn't know about its fast paths. With four
  settings DYHTM loads in 3.7 instead of 5.2 s, without any other change.
- **`.xz` files in several blocks** (the F2A has 82) are unpacked by a Rust library today, at 0.56 GB/s per
  core. The C library does more than 4 GB/s. Each block gets its own decoder, as many at once as fit in 1 GB.
- **Unpacked data lands in blocks of 512 KB**, which are the pieces above.
- **The same stream is not unpacked twice in a row.** happy theme of DEATH unpacks one of 277 KB 65,535 times, 10.6 ms
  each. That is its 684 seconds.
- 7z stays with its library. The C decoder is faster for some songs and slower for others, and unpacking
  parts side by side would save about a second for over 1 GB of memory.

## Approaches

**Storing**

1. **Chords (chosen).** About as small as zstd or smaller, nothing to unpack, and faster to load.
2. zstd over today's notes, the earlier design. F2A 87 MB instead of 22, F3 41 instead of 35, The Nuker 2 38 instead of 18.
   It needs a cache, all readers have to go by time, and loading takes longer. Only gold2 (10 instead of 54), Funky
   Stars (46 instead of 71) and the Community Merge (under 98 instead of 116) would be smaller.
3. Chords and zstd. The notes get another 2-16 times smaller (F3: 9 MB). But it brings back everything
   that is complicated about 2, for songs that then take little anyway. Nothing here stands in its way later.
4. A stream for each channel. On one core, F3 takes 25 instead of 32 MB and Hypernova 13 instead of 19, but others get a bit bigger, and
   every track has to be merged again from up to 16 streams while playing.
5. Note-ons and note-offs stored apart, without pairing them. The fastest to load, but skipping, drawing and
   seeking need the length of a note.

**Loading**

1. **Guess the cuts, look, then work (chosen).** No thread has to go through the whole track alone.
2. One thread finds the cuts, as today. All others wait for that one.
3. Read equal stretches of a file only once. 5 times faster on gold2 for each core, but normal songs get slower and up to
   3 times as big, because notes ring from one stretch into the next.
4. Find all events first, then pair them by sorting. Tried twice. Correct, but slower: real files are less
   regular than that needs.

## Steps and checks

Each step leaves a program that works. Tests come first, as before.

1. **Archives:** the three small fixes. Same notes as before, times as above. These help even if nothing else gets built.
2. **Tempo changes.** Every tick of the test songs gets the same time as before, and every time the same tick.
3. **Positions and decoders,** still with today's notes. Same messages, same picture, same speed.
4. **Chords,** with a thread per track, so giant tracks load slowly for the moment. Same notes on all test songs.
   Memory as in the table. Playing flat out, the film and the seek index are at least as fast as today.
   **If playing gets slower and stays so, stop here and tell the user.**
5. **Pieces on all cores.** Same bytes as on one core, except near the cuts. Tests with tiny pieces, wrong guesses
   made on purpose, notes that ring over many pieces, notes that never end, SysEx across a cut, 256 keys,
   and damaged files, which give the same error as today.
6. **Archives feed the pieces.**
7. **Old against new:** messages on eight songs and gold2, the F2A and Septette whole (within a tick in any
   order), drawing at many places and after seeking, memory and load time on all songs of the load test and the 105
   in `Curated`, everything again on four slow cores.

## Risks

- **Playing has not been tried with chords yet.** Reading straight through is fast. Reading many tracks a bit at a
  time depends on the decoders being kept. That is why step 4 can stop everything.
- **Memory while loading.** Up to 180 MB of chords waited for long notes in F3. The prototype keeps them loosely (32
  bytes for each chord). Half of that is possible.
- **The archive times are estimates.** Unpacking and loading share the cores.
- **Up to a sixth of F3's time** goes into the steps that are done in order, and into waiting for them. That may get
  better or worse in the real loader.

## What the prototype leaves out

SysEx, 256 keys, tempo changes, the limit for held notes, damaged files, looking again after a wrong guess, the
progress display, and putting the finished parts of the store together.

## Left to the builder

- How the store is shared between threads while loading (64 parts with a lock each worked well), and
  whether these parts are ever copied together.
- How threads wait for a piece's start. (Waking all of them at once was slow.)
- What the load info shows instead of today's numbers about packing. Notes per chord would be nice.
- The exact way into the xz library for single blocks. Its checksums are still checked.

## As built

Differences from the plan above:

- Steps 4 and 5 were built together. The loader on all cores is the only one, also for a single thread.
- **A cut can be inside a chord**: at over 4 KB of events for one tick no better place is looked for. The two halves become one chord
  again when the loose ends are written (`Writer::rewrite`). A piece that is less than a chunk when packed goes on into the
  next one. Before this, F2A took 34 MB.
- The end of a chunk is only settled when the next moment begins, as half a chord must not decide it.
- Notes that wait for a release in a later piece take about 20 bytes instead of 64 (`Releases`). F3 peaked at 910 MB before,
  at 400 now.
- Every track has a reader of its own while playing, 64 bytes for most. Sharing 4,096 of them made Septette, with 60,300 tracks,
  over 3 times slower to play, and Funky Stars 2.4 times.
- A page that gets fuller than it looked is kept, up to 4 times. Throwing it away for a shorter one was free before, but now every track
  in it is read again from the start of a chunk. With a full tick after each quiet one, as in Septette, that was 10 times slower
  without a reader thread (weak PCs, rendering to a file).
- A page entry counts up to 64 copies of its keys, so copies cost next to nothing when notes are skipped.

Measured with nothing else running (2026-12-26). Loading includes unpacking, with the file in Windows' cache. "Packed" includes
tempo changes from now on, before only notes:

| | Load, s | Packed, MB | Peak, MB | After loading, MB |
|---|---|---|---|---|
| The Nuker 2 | 0.48 -> 0.19 | 91 -> 18 | 253 -> 162 | 104 -> 26 |
| The Nuker 3 F3 | 1.46 -> 0.81 | 182 -> 36 | 503 -> 408 | 215 -> 51 |
| Nuker 3 Community Merge | 0.76 -> 0.50 | 171 -> 119 | 480 -> 408 | 207 -> 130 |
| The Nuker 4 | 5.2 -> 2.6 | 62 -> 4 | 1140 -> 701 | 75 -> 13 |
| The Nuker 4 F2A | 17.6 -> 6.5 | 404 -> 27 | 3151 -> 1536 | 433 -> 38 |
| DYHTM | 5.1 -> 3.0 | 221 -> 98 | 862 -> 1105 | 233 -> 108 |
| Funky Stars | 10.1 -> 9.5 | 121 -> 79 | 376 -> 554 | 137 -> 92 |
| gold2 | 10.0 -> 8.4 | 36 -> 109 | 1161 -> 804 | 842 -> 124 |
| Septette | 42.7 -> 37.9 | 26 -> 18 | 409 -> 393 | 101 -> 30 |
| Hypernova | 0.24 -> 0.10 | 21 -> 20 | 59 -> 112 | 29 -> 27 |
| M.U.L.E. | 0.24 -> 0.13 | 18 -> 6 | 64 -> 199 | 27 -> 22 |
| all 105 in `Curated` | 9.9 -> 5.3 | 673 -> 258 | | |

On 4 and on 2 slow cores songs load 1.5 to 2.2 times as fast as before.

Playing as fast as it can, on P-cores, in million notes per second:

| | Nothing skipped | Every note skipped | No reader thread |
|---|---|---|---|
| Hypernova | 97 -> 151 | 128 -> 200 | 57 -> 89 |
| The Nuker 2 | 174 -> 288 | 317 -> 569 | 117 -> 198 |
| The Nuker 3 F3 (1:00-1:30) | 88 -> 246 | 124 -> 360 | 75 -> 248 |
| F2A (1:00-1:30) | 172 -> 298 | 247 -> 2460 | 135 -> 282 |
| M.U.L.E. | 208 -> 227 | 445 -> 535 | 134 -> 156 |
| Funky Stars (2:11-2:15) | 278 -> 291 | 477 -> 408 | 161 -> 157 |
| DYHTM (1:00-1:30) | 140 -> 142 | 219 -> 183 | 93 -> 85 |
| Metal Crusher | 200 -> 197 | 380 -> 312 | 131 -> 121 |
| gold2's end | 85 -> 82 | 158 -> 126 | 67 -> 49 |
| Septette (1:00-1:06) | 232 -> 196 | 331 -> 286 | 134 -> 156 |

Goals that are missed:

- **Memory:** F2A has 27 MB, not 22-24, The Nuker 4 has 4.1, not 3.2. About every second join doesn't get back in step with what one
  long track would give, and leaves a chunk nobody else has. With pieces of 4 MB they have 23.7 and 3.5, but some songs need more
  memory while loading. Going on into the piece's own chunks until both agree would help, and needs the chunks that nobody
  uses any more to be dropped at the end.
- **Peak while loading:** songs under about 1 GB need up to 130 MB more than before, for the buffers of 20 threads. DYHTM and Funky Stars
  need more, too: more of them is unpacked ahead.
- **Playing** is 13-21% slower than before when every note is skipped on Funky Stars, DYHTM, Metal Crusher, Septette and gold2, Septette also
  with nothing skipped (16%), and gold2 without a reader thread (27%). They have few notes per chord, or a few notes each on thousands of tracks.
