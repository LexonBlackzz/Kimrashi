# Watch mode and the queue

"My call" marks what the user has not decided and can still change. Everything else follows from what they
said or picked.

## Intent

The user mostly uses Kimrashi to watch MIDIs. Today there is no fullscreen, the top bar and the seek bar are
always on screen, and only the first of several dropped files opens. Watching should be: drop some songs, press
F11, lean back.

**Success:** a folder of black MIDIs plays from start to end in fullscreen with nothing on screen but the notes,
the keyboard and the stats card the user chose, without touching mouse or keyboard.

## Goals

- Fullscreen, with bars that appear when the mouse moves and never move or resize the notes.
- A queue: several files or a folder play one after another.
- A list of the queue: jump to a song, reorder, remove, add.

## Non-goals

- Loop, shuffle, repeat, saved playlists, recent files.
- Loading the next song ahead of time.
- Queueing every MIDI inside one archive.
- Key heat and the density graph: separate designs, after this one.

## Anti-goals

- Two songs in memory when one song follows another by itself.
- Slower frames, or notes that jump when the bars come or go.
- A second look: the list is made of the controls the settings already use.

## Approaches

Where the list goes:

1. **Right panel, where the settings are (picked by the user, and recommended).** One of the two is open at a
   time. Room for long folders, stays open while files are dragged in, and the settings panel already has both
   forms this needs: beside the notes and over them. Cost: queue and settings can't be seen together.
2. **Left panel.** Both can be open, but the notes are squeezed from two sides and it covers the stats card in
   fullscreen.
3. **Pop-up over the seek bar.** Never resizes the notes, but is cramped for a folder and closes when the user
   clicks over to Explorer for more files.

How the bars appear in fullscreen: they are drawn **over** the notes. The other way, giving them room as in a
window, resizes the note view each time, which repaints everything and makes the picture jump.

## Watch mode

- **F11** or "Fullscreen" in the "..." menu turns it on and off. **Esc** also leaves it, but first does what it
  does today: cancel a load, close a dialog or an open menu.
- It is borderless fullscreen on the monitor the window is on. Leaving it brings back the window as it was,
  maximised or not. It is not remembered between runs (my call).
- The notes and keyboard always fill the whole screen. Top bar, seek bar and the open panel lie over them.
- The bars and the cursor hide 2 s after the mouse last moved, was clicked or was scrolled. A movement under 3 points doesn't
  count, so a jittery mouse on the desk doesn't bring them back (my call). They come and go at once, without a
  fade (my call).
- They stay while the mouse is on them, while the queue or the settings are open, while a menu or dialog is
  open, while the seek bar is dragged, while a number is typed, and while no song is loaded.
- Space, the arrow keys and the queue's keys work without bringing the bars back.
- The stats card stays as set. The top bar covers its upper edge while it is shown; the card does not move
  (my call).
- Loading and problem notices show in watch mode too, below the top bar when that is shown.
- On Windows the bar's window buttons stay: Minimize and Close as always, and Restore leaves fullscreen. The
  bar can't be dragged and the edges don't resize.

## The queue

**Filling it**

| What | Does |
|---|---|
| Drop files or folders, panel closed | Replaces the queue and plays the first |
| Drop files or folders, queue open | Adds them at the end; plays if no song is loaded |
| Open (button, Ctrl+O) | As a drop with the panel closed; several files can be picked |
| "Add" in the panel | Picks files and adds them at the end |
| Files and folders on the command line | As a drop with the panel closed; `--from` counts for the first song |

- The window system doesn't say where in the window a file is dropped, so it is the open queue that decides,
  not the mouse. The message shown while dragging says which it will be: "Drop to play" or "Drop to add to the
  queue".
- Files dropped together are sorted by name, with numbers by value ("2" before "10"). A folder's songs are
  sorted by their path in the same way.
- A folder gives every file in it and its subfolders that has one of the endings Kimrashi opens. Links to other
  folders are not followed (my call). The search runs on its own thread, because a USB drive can take long; the
  panel shows "Looking for songs..." meanwhile, and a new drop that replaces the queue ends the search.
- An archive with several MIDIs asks which one, as today, if it is the only thing opened. Otherwise the largest
  one plays (what loading an archive without a choice does today).

**Playing it**

- When a song ends by itself, the next one loads and plays. The finished song is let go **before** the next is
  read, so memory never holds both. The notes are empty until it starts, with the usual loading notice, not the
  "Drop a MIDI file here" picture.
- Clicking a song, Next and Previous load it while the current song plays on, as opening a file does today.
  Cancelling returns to the current song. For that moment both are in memory, also as today.
- Previous goes back to the start of the song if more than 3 s have played, else to the song before (my call).
- After the last song nothing follows; it stays at its end as today.
- A song that can't be opened shows its problem for 3 s, then the next one loads. Its row is marked and it is
  passed over from then on; clicking it tries again. If no song is left that opens, playing stops.
- Pausing, Stop and Unload don't move the queue on. Cancelling a load that followed a finished song stops there.
- An FL project whose opening plays before the rest has loaded has not ended when the opening has.
- The queue is forgotten when Kimrashi closes (my call).

**Controls**

- Top bar: Previous and Next around Play, only when the queue holds more than one song, and a Queue button beside
  Settings, always there. In a narrow window Previous and Next move into the "..." menu together with Tempo and
  Note speed.
- Keys (my call): Ctrl+Right next, Ctrl+Left previous, Ctrl+L opens and closes the queue. The arrow keys alone
  still seek 5 s.

## The panel

```
+--------------------------------------+
| Queue   3 of 12        [Add] [Clear] |
+--------------------------------------+
|   DYHTM Community Merge.xz    824.2M · 5:12 |
|   gold2.mid                    18 MB |
| > The Nuker 3 F3.mid      529.4M · 4:31 |  <- playing: tinted, with the play mark
|   Toilet Story 3.mid         1.7 GB x |  <- under the mouse: remove
| ! broken.mid             can't open |
+--------------------------------------+
```

- Same place, width and behaviour as the settings: beside the notes, or over them in a window under 900 points and
  in fullscreen. Opening one closes the other; settings are saved then, as when they are closed.
- A row shows the name and the file's size. Once the song has been loaded in this run it shows notes and length
  instead; finding them out earlier would mean reading the whole file. Hover shows the full path.
- Click plays. Dragging a row moves it, and the list scrolls when the drag reaches its edge. The x that appears
  under the mouse removes it.
- With the keyboard, on a focused row: Enter plays, Delete removes, Alt+Up and Alt+Down move it.
- Removing the song that is playing doesn't stop it; the song that followed it is next. Clear removes everything but
  that song.
- When the panel opens or the song changes, the list scrolls to the playing song, unless a row is being
  dragged.
- Only rows in sight are laid out: a folder can hold thousands.
- Empty: "Drop files or a folder here."

## Constraints

- egui 0.32 and our own controls, no new dependency.
- Windows and Linux. The bar has no window buttons on Linux; the rest is the same.
- Song memory and thread priorities stay as they are.

## Checking it

- The queue's rules (order of names, what is next after remove, move and failures, no endless run through broken files)
  are plain code with tests.
- The interface is tested without a window, with the existing hand that presses keys and buttons: hiding after
  2 s, staying while a panel is open, Esc's order, the size of the notes with and without bars, panel swapping.
- Memory: two songs in a row must peak no higher than the bigger one alone, give or take what the allocator keeps.
- By the user, on a real screen: F11 and back from a normal and a maximised window, on both graphics settings.

## Left to the builder

- How watching and the open panel are held in the program's state, and which files the code goes into.
- How the end of a song is told apart from a pause at its end.
- Whether files dropped together can arrive over two frames, and if so, joining them.
- The icons for Queue, Next and Previous, in the style of the others.
