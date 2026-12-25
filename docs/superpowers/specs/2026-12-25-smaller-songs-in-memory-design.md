# Songs take less memory: zstd, in the order they are played

Status: replaced by `2026-12-25-chords-and-fast-loading-design.md`, never built. Storing notes as chords
makes most songs smaller still, with nothing to unpack. Written 2026-12-25.

## Intent

The whole song stays in memory, but packed: only what is being played or drawn right now is unpacked.
The biggest songs then take about a quarter of today's memory, and nobody notices any other difference.

It started with sharkmidi, which keeps The Nuker 2's notes in 21 MB with zstd where Kimrashi takes 91.

## Goals

- Songs that take over 32 MB today take much less (table below).
- Every song sends exactly the same messages and draws exactly the same picture as today.
- Playing flat out is at most 15% slower for songs that are packed, and no slower for those that are not.
  (At normal speed that is 6% of one core in the worst second of the worst song tested.)
- Loading takes at most 0.1 s longer, and needs at most 10% more memory at its peak.

## Non-goals

- Faster loading. zstd does not help there; that is a job of its own.
- A smaller file on disk, or keeping packed songs on disk.
- A setting. The sizes below are constants in the code.

## Anti-goals

- A stutter because a block has to be unpacked first.
- Small songs that get slower so that big ones get smaller.
- Drawing or seeking that unpacks the song over and over.

## Decided by the user

- The whole song stays in memory.
- zstd, with the notes sorted by when they are played. No format of our own on top.

## What it gives

Measured on real songs with throwaway tests, in MB. "Cache" is the unpacked part, with playing and
drawing (5 s of notes on screen) at the same time. The last column is the sum with the chunk table.
(Millions of bytes, as the program shows them: a cache of 32 MB below is 34 here.)

| | Now | Notes | Lists | Cache | Then |
|---|---|---|---|---|---|
| The Nuker 4 F2A | 404 | 324 → 29 | 70 → 13 | 34 | **about 87** |
| The Nuker 3 F3 | 182 | 162 → 23 | 14 → 3 | 8 | **about 41** |
| Nuker 3 Community Merge | 171 | 159 → 52 | 7 → not measured | 34 | **under 98** |
| Funky Stars | 121 | 73 → 4 | 46 → 6 | 34 | **about 46** |
| The Nuker 2 | 91 | 84 → 17 | 4 → 1 | 17 | **about 38** |
| The Nuker 4 | 62 | 48 → 4 | 12 → not measured | 34 | **under 51** |
| gold2 | 36 | 2 → 0.1 | 34 → 1 | 8 | **about 10** |
| Septette, Hypernova, M.U.L.E., Ouranos | 26, 21, 18, 8 | | | | as now |

The seek index and the synth's own memory come on top, as today.

## How a song is stored today

- Each track is a list of chunk numbers. A chunk is up to 1 KB of notes, and equal chunks are stored once
  (`MidiFile::tracks`, `chunks`, `store`).
- Chunks lie in the store by a hash of what is in them, so at random. zstd in blocks saves as much there,
  but nearly every chunk a track goes on to is in another block: playing would unpack 130 times what
  it reads.

## Approaches

1. **zstd over chunks sorted by when they are first played, one cache for all tracks (chosen).** What is
   played together lies together, so a block is unpacked about once. Chunks that come again later point
   back to an older block, which is what the cache is for.
2. **A format of our own:** delays, keys, velocities and lengths apart, then zstd. Mostly 10-30% smaller
   than 1, but Funky Stars gets bigger, unpacking takes up to twice as long, and the fields have to be put
   together again for every note. Our records already are the step made for MIDI (The Nuker 2: 1,138 MB → 91).
3. **One stream of all tracks, as sharkmidi has it.** Copied tracks would be stored again every time:
   Septette's 17.7 billion notes fit in 26 MB only because they are not. Drawing and seeking also need
   the tracks apart.

## The design

### Blocks

- While loading, every chunk remembers the first tick it is played at (the packer knows it; of several
  uses the earliest counts). At the end, chunks are sorted by that tick and put into blocks of about
  16 KB. A block ends with a whole chunk, so a chunk is never in two blocks. One chunk with a huge SysEx
  may make its block bigger.
- All cores pack the blocks with zstd level 3, straight from where the loader has the chunks. Then
  those are freed. Sorting and packing took 0.02-0.06 s in every song, the F2A included.
- **16 KB:** 64 KB saves another 5-30%, but far more is unpacked again and again.
- **Which songs:** those whose notes and lists take over 32 MB together. All others stay as they are
  today, unpacked and unsorted (sorting alone did not make playing faster: 96-104%). Until lists are packed
  too (step 4) only the notes count: gold2 has 2 MB of them and would only gain a cache.

### Lists

Once the notes are packed, the lists are most of what is left (70 of 109 MB in the F2A, nearly all of gold2).

- Chunks are numbered in the order they are played, and a list is cut into parts of 128 numbers, each
  stored as the step from the one before.
- Each part also holds the first number of the part after it. So a reader at its end knows what comes next without
  opening the next part, which may be played much later.
- Parts are sorted by when they are played, and packed in blocks of their own that use the same
  cache.
- Tracks that are the same keep sharing one list.

### The cache

- One for each song, shared by playing and drawing, for all tracks together. A cache per track would
  not work: Funky Stars has 27,597 different ones.
- It starts at 8 MB. When more than 16 MB had to be unpacked *again* within a second, it grows by 8 MB, up
  to 32. Blocks unpacked for the first time don't count, so seeking doesn't make it grow. In the tests F3
  stayed at 8, The Nuker 2 ended at 16, the others at 32.
- When it is full, the block that was not used for longest goes. (Nearly the longest is good enough,
  if that is cheaper.)
- A block in use can't go away: readers hold on to it. If two threads want the same block, one unpacks
  it and the other waits for that block only.
- Unpacking a block takes about 10 µs. In the worst second of any song tested it adds up to 57 ms on
  one core, which is 6% of that core (Nuker 3 Community Merge); 13 ms or less in the others.

### Readers must not open what they don't need yet

Drawing asks every track for the tick of its next note, 20 times per second of song. Today that is a look into the
store. With blocks it would unpack what is only played minutes later. So:

- A reader (`TrackReader`) knows the tick of its next record, and asking for it opens nothing.
- When a chunk ends, the next record is in another chunk. Its delay is in the chunk table, so that needs
  only the list. (A delay too long for its field there is looked up in the block. That is rare.)
- A new reader has to know its first tick too, so the song makes it. Today it is an empty one that anyone makes.
- The position in the store that readers have today goes away, so a reader gets smaller. The seek index
  is mostly readers and shrinks with it.

### Reading the whole song goes by time, not by track

Some code reads one track from start to end, then the next. In a store sorted by time that would unpack
nearly every block for nearly every track.

| Reads all of a song | Then |
|---|---|
| Seek index, in the background after loading | all tracks up to the next snapshot, then on to the one after |
| Seeking before the index is ready | the same steps |
| "Diagnose MIDI" | the same steps |
| Finding which tracks have notes (perspective view) | no walk: the loader knows it for every track and keeps it |

Such a walk brings its own cache of 8-32 MB and drops it at the end. So it can't throw out what the player needs,
and it doesn't make the player's cache grow. Video export does the same.

A seek with the index reads up to 10 s before the target and what is on screen. That was at most 88 ms
of unpacking on one core (Nuker 3 Community Merge) and 24 ms or less in the other songs, and all cores share it.

### What you see

- "MB packed" next to the file name counts packed notes, lists and the table.
- The load info gets a line for the cache: how much is unpacked, and its limit.

## Steps and checks

Each step leaves a program that works. Tests come first, as before.

1. **Readers know their next tick.** Nothing is packed yet. Same messages, same speed (at least 98%).
2. **Walks go by time.** The seek index is the same as before, entry by entry. Building it takes
   at most a quarter longer (it runs in the background).
3. **Notes in blocks, with the cache.** Tests with tiny blocks and a cache of a single block, so that
   everything is unpacked and thrown out all the time, on many threads.
4. **Lists in blocks.** The same tests.
5. **Displays,** then everything old against new:
   - All message checks: 48 comparisons on eight songs, and gold2, the F2A and Septette whole.
   - Drawing: the same notes for the same window, at many places and after seeking.
   - Memory of the running player on the songs in the table, while playing and drawing, after 30 random seeks.
   - Load time and peak on all songs of the load test.
   - Playing flat out, with and without skipping. The densest seconds of Funky Stars and Nuker 3 Community Merge
     in the window: no late notes and no lost frames that aren't there today.
   - The same on four slow cores.

If step 3 misses its goals, stop there and tell the user: steps 1 and 2 do no harm, and nothing is lost.

## Risks

- **The sizes come from a simulation.** It follows the exact order of the notes, but the real player reads in
  pages and draws in steps of 50 ms. The real numbers come in step 3.
- **Zooming far out** puts more of the song on screen, so more has to be unpacked at once. The first
  picture may take a bit longer there. To be measured.
- **The player's thread waits for an unpack** when a block isn't there yet. It reads ahead of the
  clock, so 10 µs don't matter, but the densest passages have to be checked.
- **SysEx messages** are read from the store when they are sent. They have to be found again after their block is
  gone.

## Left to the builder

- What a chunk's place looks like in the table, as long as the table doesn't get bigger than today
  (16 bytes per chunk).
- How the cache is built (locks, reused buffers), and the order of chunks that start at the same tick.
- The step length of the walks by time.
- Whether video export reads through a cache of its own or the song's.
