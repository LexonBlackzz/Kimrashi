# Watch Mode and Queue Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Play a folder of MIDIs one after another, in fullscreen, with bars that only show when the mouse moves.

**Architecture:** `queue.rs` holds the queue's rules as plain code without egui. `AppState` drives it: opening fills it, the player's "song ended" message moves it on. `queue_ui.rs` draws it in the panel the settings use. Watch mode is a flag plus a small state that decides whether the bars show; when it is on, the same bars and panels are drawn in egui `Area`s over the notes instead of in panels beside them.

**Tech Stack:** Rust 2021, egui/eframe 0.32.3, crossbeam-channel.

**Spec:** `docs/superpowers/specs/2026-12-29-watch-mode-design.md`

## Global Constraints

- egui 0.32.3 and `vendor/egui-wgpu` stay as they are. No new dependency.
- Windows and Linux. Without its own title bar (Linux) the top bar has no window buttons.
- The note view never changes size because bars, notices or panels come or go in watch mode.
- When one song follows another by itself, the finished one is dropped before the next is read.
- Song memory format, thread priorities, `settings.json` and exported videos don't change. Nothing of the queue or of watch mode is saved.
- Times: bars hide after 2 s, mouse movement under 3 points doesn't count, a problem shows for 3 s, Previous restarts after 3 s.
- Keys: F11, Esc, Ctrl+Right, Ctrl+Left, Ctrl+L. Plain arrows still seek 5 s, Space still plays and pauses.
- Colours only from `theme::Colors`, controls from `widgets.rs`, line icons in `icons.rs`.
- Commit messages: no `Co-Authored-By` and no "Generated with" lines. Work on branch `feat/watch-mode`. Don't push.
- Stop only processes you started, by id. If `target\release\kimrashi.exe` is running the user is playing: build with another `CARGO_TARGET_DIR`. Build at low priority; graphics tests must run while the CPU is otherwise idle.
- Check the interface with `Hand` (`src/shots.rs`) and `tools/ui-shot.sh`, not with windows on the user's screen.

"Run the tests" means `cargo test --release --locked`. Expected: all pass.

## Review Focus

1. **The moment between two songs in watch mode:** no song is loaded then, but the bars must not flash up. (Task 4)
2. **A song ends just as the user picks another:** the late "ended" message of the old song must not skip the new one. (Task 2)
3. **Reordering or removing while a song is loading:** the right row becomes the playing one, whatever its place is by then. (Task 1)
4. **A folder with a RAR in several parts:** it is one song, not one song and several broken ones. (Task 1)
5. **A new drop during the 3 s after a problem, or during a folder search:** only the new drop plays; nothing jumps in afterwards. (Task 2)

## Known limit

`AppState::update` runs only while the window repaints. If Windows stops that while minimised, the next song starts when the window is back. Task 5 finds out; report it, don't build around it.

## Files

| File | Holds |
|---|---|
| `src/queue.rs` (new) | songs, order, what is next, finding files in folders |
| `src/queue_ui.rs` (new) | the queue panel |
| `src/watch.rs` (new) | whether the bars show |
| `src/main.rs` (change) | opening through the queue, song ends, failures, keys, F11 and Esc |
| `src/chrome.rs` (change) | new buttons, bars over the notes, drop hint, notice for searching |
| `src/settings_ui.rs` (change) | the panel's frame, shared with the queue |
| `src/icons.rs` (change) | `Previous`, `Next`, `Queue` |
| `src/update.rs` (change) | `Updater::is_open(&self) -> bool` |
| `src/shots.rs` (change) | the hand drops files, gets telemetry, sees window commands and the cursor |
| `README.md` (change) | watch mode, the queue, the keys |

---

### Task 1: The queue's rules

**Files:** Create `src/queue.rs` (tests in its `mod tests`). Modify `src/main.rs` (`mod queue;`).

**Interfaces, produces:**

```rust
#[derive(Clone, Debug)]
pub struct Song {
    pub id: u64,                    // given by Queue, unique for the run, never reused
    pub path: PathBuf,
    pub entry: Option<String>,      // the file inside an archive that was picked
    pub size: u64,
    pub facts: Option<(u64, u64)>,  // notes, microseconds; known once loaded
    pub broken: bool,
}
impl Song {
    pub fn new(path: PathBuf, entry: Option<String>) -> Self;  // reads the size; id 0
    pub fn name(&self) -> String;                              // "song.mid" or "songs.zip › two.mid"
}

#[derive(Default)]
pub struct Queue { /* songs: Vec<Song>, at: usize, playing: bool, next_id: u64 */ }
impl Queue {
    pub fn songs(&self) -> &[Song];
    pub fn get(&self, id: u64) -> Option<&Song>;
    pub fn current(&self) -> Option<usize>;             // index of the playing song
    pub fn replace(&mut self, songs: Vec<Song>);        // nothing is playing after it; at = 0
    pub fn add(&mut self, songs: Vec<Song>) -> Option<u64>;  // id of the first added
    pub fn next(&self) -> Option<u64>;
    pub fn previous(&self) -> Option<u64>;
    pub fn aim(&mut self, id: u64);                     // if nothing is playing, `next` starts looking here
    pub fn started(&mut self, id: u64);                 // it is the current one, and not broken
    pub fn learn(&mut self, id: u64, notes: u64, us: u64);
    pub fn failed(&mut self, id: u64);                  // marks it broken
    pub fn ended(&mut self);                            // nothing plays; `next` looks after the one that did
    pub fn unloaded(&mut self);                         // nothing plays; `next` looks from the one that did
    pub fn remove(&mut self, id: u64);
    pub fn move_to(&mut self, id: u64, to: usize);      // `to`: its index afterwards
    pub fn clear(&mut self);                            // keeps the current song
}

pub fn natural(a: &str, b: &str) -> std::cmp::Ordering;
pub fn collect(paths: Vec<PathBuf>, stop: &AtomicBool) -> Vec<Song>;
```

`at` is the playing song's index while `playing`, else the gap before `songs[at]`. That one rule gives `next` after a removal, an end and an unload: the first song that isn't broken from `at + 1` (playing) or from `at` (not playing). `previous` is the last one before `at` that isn't broken. An id that isn't in the queue any more changes nothing, except that `started` then leaves nothing playing.

- [ ] **Step 1: Write the failing tests.** Helper `q(n)`: a queue of `n` songs `0.mid`, `1.mid`..., helper `ids`. Tests and what they assert:

```rust
#[test] fn songs_follow_each_other_to_the_end()      // start 0 of 3; ended+next+started gives 1, 2, then next() == None
#[test] fn after_removing_the_playing_song_its_follower_is_next()  // [0,1,2] playing 1, remove 1: current None, next 2, previous 0
#[test] fn moving_keeps_the_playing_song()            // playing 1, move id0 to the end: current is still id1, at index 0; next is id2
#[test] fn a_song_moved_or_removed_while_it_loads()   // aim(2); move id2 to 0; started(2): current == Some(0). And: remove(2); started(2): current None, no panic
#[test] fn broken_songs_are_passed_over()             // 0 plays, 1 failed: next is 2; previous from 2 is 0; started(1) makes it whole again
#[test] fn a_queue_of_broken_songs_stops()            // aim, fail next() until None: takes exactly 4 rounds for 4 songs
#[test] fn unloading_stays_ended_moves_on()           // playing 1: unloaded -> next 1; playing 1: ended -> next 2
#[test] fn clear_keeps_what_plays()                   // playing 1 of 3: one song left, current Some(0); nothing playing: empty
#[test] fn names_sort_as_people_count() {
    let mut v = ["b 10.mid", "B 2.mid", "a.mid", "b 02 x.mid", "b 99999999999999999999999.mid", "東方.mid"];
    v.sort_by(|a, b| natural(a, b));
    assert_eq!(v, ["a.mid", "b 02 x.mid", "B 2.mid", "b 10.mid", "b 99999999999999999999999.mid", "東方.mid"]);
}
#[test] fn a_folder_gives_its_songs() {
    // temp folder: "10.mid", "2.mid", "notes.txt", "sub/1.MID", "set.part1.rar", "set.part2.rar", "set.part03.rar", empty folder "e"
    // collect([folder]) names, by path: ["2.mid", "10.mid", "set.part1.rar", "sub/1.MID"]
    // collect([folder/"notes.txt"]) gives it: a file named directly is not filtered
    // collect with `stop` set gives nothing
}
```

- [ ] **Step 2: Run** `cargo test --release --locked queue::` Expected: doesn't compile, the functions are missing.
- [ ] **Step 3: Implement.**
  - `natural`: case-insensitive; a run of ASCII digits compares by value, without parsing it into a number (skip leading zeros, then longer is larger, then digit by digit). Names that are equal that way fall back to the plain comparison, so the order is total.
  - `collect`: the given paths sorted by file name; a folder is replaced by its files, sorted by path relative to it. In folders only files whose lower-case ending is in `archive::EXTENSIONS`, and no `.partN.rar` with N above 1. Links to folders are not entered (`DirEntry::file_type`). Unreadable folders are skipped. `stop` is looked at once per folder entry.
- [ ] **Step 4: Run** `cargo test --release --locked queue::` Expected: pass.
- [ ] **Step 5: Commit** `The queue's rules: order, what is next, and the songs of a folder`

---

### Task 2: Songs play one after another

**Files:** Modify `src/main.rs`, `src/chrome.rs` (unload, notice, empty screen), `src/shots.rs`.

**Interfaces, consumes:** `Queue`, `Song`, `collect` from Task 1.

**Produces:**

```rust
// AppState fields
queue: queue::Queue,
loading_id: Option<u64>,        // the queue's song that `loading` loads
skip_at: Option<f64>,           // egui time at which the next song loads after a problem
looking: Vec<Looking>,          // folder searches under way
/// Dropping it stops its thread (Drop sets `stop`).
struct Looking { rx: Receiver<Vec<queue::Song>>, stop: Arc<AtomicBool>, add: bool }

// impl AppState
fn open_paths(&mut self, paths: Vec<PathBuf>, add: bool);
fn enqueue(&mut self, songs: Vec<queue::Song>, add: bool);
pub(crate) fn play_song(&mut self, id: u64);
pub(crate) fn next_song(&mut self);
pub(crate) fn previous_song(&mut self, now_us: u64);
fn song_ended(&mut self);
pub(crate) fn idle(&self) -> bool;   // no song, nothing loading, no skip_at, not looking

/// Whether `t` says that `song` has just played to its end.
fn has_ended(was_playing: bool, t: &PlayerTelemetry, song: &SongData) -> bool;

// shots::Hand
pub telemetry: crate::player::Latest<crate::PlayerTelemetry>,   // the sending end; `new` used to drop it
pub fn drop_files(&mut self, paths: &[&std::path::Path]);       // one frame with them in `dropped_files`
pub fn until(&mut self, done: impl Fn(&AppState) -> bool);      // frames with 10 ms sleeps, panics after 30 s
pub fn seconds(&mut self, s: f32);                              // that many seconds of 1/60 s frames, without sleeping
```

**Behaviour the signatures don't show**

- `open_paths`: with `add == false` and one path that is a file, an archive with several MIDIs asks as today (`choosing`); the answer makes a queue of that one song with its `entry`. Everything else goes through `collect`: here and now if no path is a folder, else on a thread (`looking`). `start_loading(path)` stays as `open_paths(vec![path], false)`.
- `add == false` ends every search under way and clears `skip_at` at once. The queue itself is replaced when the songs are there. A folder without songs leaves queue and song alone and shows the problem "No MIDI files in that folder."
- `enqueue`: replacing plays the first song. Adding plays the first added only if `current_song` is none and nothing loads.
- `play_song`: clears `skip_at`, `queue.aim(id)`, `load_entry`, then sets `loading_id` (`load_entry` cancels the load before it, which clears `loading_id`). The current song plays on meanwhile, as today.
- `poll_loading`: `queue.started(id)` whenever a song of the queue starts, also an FL project's opening; `learn` when it is whole. On failure `queue.failed(id)`, and `skip_at = now + 3.0` if `queue.current()` is none and `queue.next()` is some. When `skip_at` has come: `play_song(next)`. Needs egui's time (`ctx.input(|i| i.time)`), so pass it in.
- `has_ended`: `was_playing && !t.is_playing && t.midi_path == song.path && t.duration_us > 0 && t.playback_time_us >= t.duration_us`, with `t` as it was received. `was_playing` is `last_telemetry.is_playing` before it is replaced.
- `song_ended`: does nothing while something loads or without a next song. Otherwise takes `next()`, then `queue.ended()`, drops the song as `unload` does, and only then `play_song`.
- `unload` calls `queue.unloaded()` and clears `skip_at`; `stop` clears nothing. `cancel_loading` from the user also ends searches.
- `previous_song`: more than 3,000,000 us played: `seek(0)`. Else the song before; without one `seek(0)`.
- The empty screen (`invitation` and its button) shows only when `idle()`.
- `notice` gets a third kind, `Notice::Looking` ("Looking for songs…" with Cancel), shown when nothing loads and a search runs. Esc cancels it as it does a load.
- Open (Ctrl+O and button) uses `pick_files`. Dropped files: all of `dropped_files`. Files of one drop could come in two frames: check winit's drop handler (`winit-0.30/src/platform_impl/windows/drop_handler.rs` sends them in one loop); if they can, gather them until a frame brings none.
- Command line: every argument that isn't an option is a path; `--from` goes to the first song, as `open_at_us` does now.
- Ctrl+Right and Ctrl+Left are consumed before the plain arrows, and not while a text field has the focus.

- [ ] **Step 1: Extend `Hand`** as above, and add a test helper `song_file(dir, name, notes: u8) -> PathBuf` from the MIDI bytes `a_lost_frame_is_rendered_by_the_next` builds; make that test use it. Run the tests. Expected: pass.
- [ ] **Step 2: Write the failing tests** in `src/shots.rs`. `end(&mut hand)` sends telemetry with `is_playing: false`, the current song's path and duration, and the time at its end, then runs a frame.

```rust
#[test] fn dropped_files_play_one_after_another() {
    // drop "10.mid" and "2.mid"; until a song is there: its path ends in "2.mid", queue.current() == Some(0)
    // end(): in that same frame current_song.is_none() && loading.is_some()   (never two in memory)
    // until loaded: "10.mid". end(): it stays loaded, nothing loads
}
#[test] fn a_late_end_of_another_song_skips_nothing()  // playing "2.mid"; telemetry at the end of a path "old.mid": still "2.mid", nothing loads
#[test] fn a_pause_at_the_end_is_not_an_end()          // has_ended(false, ..) is false; a time before the end is false; the real one is true
#[test] fn a_broken_song_is_shown_and_passed_over()    // drop "1.mid" (b"nonsense"), "2.mid": problem shows, after 2.9 s nothing loads, after 3.1 s "2.mid" loads and plays; songs()[0].broken
#[test] fn a_song_deleted_since_is_passed_over()       // delete "2.mid" of three after dropping; end(): the third plays 3 s later
#[test] fn a_new_drop_ends_the_wait()                  // broken "1.mid" + "2.mid"; at 1 s drop "9.mid"; after 5 s "9.mid" plays and the queue holds one song
#[test] fn a_click_on_a_broken_song_leaves_the_music() // "2.mid" plays, play_song(broken id): problem shows, "2.mid" plays on, skip_at is none
#[test] fn a_folder_is_searched_and_played()           // folder of three: until loaded, songs().len() == 3
#[test] fn an_empty_folder_changes_nothing()           // a song plays; drop an empty folder: the problem's text, song and queue unchanged
#[test] fn control_and_arrows_change_the_song()        // Ctrl+Right: the second loads. Ctrl+Left within 3 s: the first. After app.seek(4_000_000): PlayerCommand::Seek(0) is sent, no load
#[test] fn unload_and_cancel_stop_the_queue()          // after unload(), 5 s: nothing loads. After end() and Esc during the load, 5 s: nothing loads
```

- [ ] **Step 3: Run** `cargo test --release --locked shots::` Expected: the new tests fail (first: only one file opens).
- [ ] **Step 4: Implement.**
- [ ] **Step 5: Run the tests.** Existing ones about archives and notices must pass unchanged, except that `notice` takes its new argument.
- [ ] **Step 6: Commit** `Several files or a folder play one after another`

---

### Task 3: The list, and its buttons

**Files:** Create `src/queue_ui.rs`. Modify `src/main.rs`, `src/chrome.rs`, `src/settings_ui.rs`, `src/icons.rs`, `src/shots.rs`.

**Interfaces, consumes:** Task 1's `Queue`; Task 2's `play_song`, `next_song`, `previous_song`, `open_paths`, `looking`.

**Produces:**

```rust
// chrome.rs
#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub enum Panel { #[default] Closed, Settings, Queue }
// Press gains Previous, Next, Queue. Bar gains `queue_open: bool` and `several: bool` (more than one song).
pub fn drop_hint(ctx: &egui::Context, text: &str);

// AppState: `panel: Panel` replaces `show_settings: bool`
pub(crate) fn toggle_panel(&mut self, which: Panel);   // replaces toggle_settings; saves settings when they close, also by a switch to the queue

// settings_ui.rs: the frame both panels are shown in, beside or over the notes
pub(crate) fn side_panel(ctx: &egui::Context, id: &str, add: impl FnOnce(&mut Ui));

// queue_ui.rs
impl AppState { pub(crate) fn queue_panel(&mut self, ctx: &egui::Context); }
/// Where a row dropped at `y` goes, for a list of `n` rows whose first begins at `top`.
pub fn place(y: f32, top: f32, n: usize) -> usize;
```

**What it looks like and does**

- Heading "Queue" (heavy 16), "3 of 12" in the quiet colour ("12 songs" when none of them plays), at the right buttons "Add" and "Clear" (dimmed when empty). Under it, while a folder is searched, "Looking for songs…".
- Rows `widgets::HEIGHT` tall in `ScrollArea::show_rows`, no spacing. Left a 24-point column: play mark on the playing row (ground `c.chosen`), `Icon::Warning` in `c.bad` on a broken one. Then the name, cut with "…". At the right in 13 and quiet: "529.40M · 4:31" (`ui::si`, `ui::short_time`) once known, else the size (`ui::bytes`), or "can't open". Under the mouse a small close button takes the right end. Hover shows the full path.
- Click plays. A drag shows an accent line where the row will land and moves it when the button is let go. Its state is `queue_drag: Option<u64>` in `AppState`, and the release is taken from the pointer, not the row: the row may have scrolled out of sight. Within 24 points of the list's edge the list scrolls.
- A focused row: Enter plays, Delete removes, Alt+Up and Alt+Down move it and it keeps the focus (row ids come from the song's id).
- The list scrolls to the playing song when the panel opens and when the song changes, not while a row is dragged.
- Empty: "Drop files or a folder here." in quiet, centred.
- "Add" picks several files and adds them. Drops add while `panel == Panel::Queue`; the hint then says "Drop to add to the queue", else "Drop to play".
- Top bar from the right: window buttons, Settings, Queue, "…". Previous and Next stand left and right of Play when `several`. In the last step of `parts_to_drop` they go into the "…" menu with the steppers, so their width counts in `needed` and in `saves[3]`. Queue is always there. Hover: "Queue (Ctrl+L)", "Previous (Ctrl+←)", "Next (Ctrl+→)".
- A notice keeps clear of a panel over the notes whichever panel it is.

- [ ] **Step 1: Write the failing tests.**

```rust
// queue_ui.rs
#[test] fn a_row_lands_where_the_line_is()   // place(top - 50) == 0; middle of row 2 of 5 == 2; far below == 4; n == 1 gives 0
#[test] fn the_list_plays_moves_and_removes()
    // three songs, Ctrl+L: "Queue" and "1 of 3" show. Click the third's name: it loads.
    // Drag the first below the last: order 2,3,1. Hover a row and click its x: two songs left. "Clear": only the playing one is left
#[test] fn the_list_works_with_the_keyboard() // focus a row with Tab: Alt+Down moves it and it keeps the focus, Delete removes it, Enter loads the next focused
#[test] fn one_panel_at_a_time()              // Ctrl+comma, Ctrl+L: "Search settings" is gone, "Queue" shows; Ctrl+L closes; the notes are as wide as before
#[test] fn a_drop_on_the_open_queue_adds()    // a song plays, queue open, drop another: two songs, the first plays on. Closed, drop: one song
#[test] fn ten_thousand_songs_draw_quickly()  // 10,000 songs: fewer than 100 text shapes contain ".mid"
// chrome.rs
// `everything_that_must_stay...`: add Press::Queue, and with `several` the menu (Previous and Next in it) at 560 wide
#[test] fn a_wide_bar_has_previous_and_next_only_for_several_songs()
```

- [ ] **Step 2: Run** `cargo test --release --locked` Expected: the new tests fail to compile.
- [ ] **Step 3: Implement.** `Hand::more()` moves 40 points left (Queue stands between). The width in `the_menu_stays_open_for_its_steppers` for Linux grows by 40. `show_settings` in tests becomes `panel == Panel::Settings`.
- [ ] **Step 4: Run the tests.**
- [ ] **Step 5: Look at it:** `tools/ui-shot.sh target/shots 1280x760 - open:<a midi> key:ctrl+L shot:queue size:560x360 shot:narrow`, and once with a light theme. The list lines up, nothing overlaps, long names are cut.
- [ ] **Step 6: Commit** `A list of the queue beside the notes, and buttons for the next and previous song`

---

### Task 4: Watch mode

**Files:** Create `src/watch.rs`. Modify `src/main.rs`, `src/chrome.rs`, `src/settings_ui.rs`, `src/queue_ui.rs`, `src/update.rs`, `src/shots.rs`.

**Interfaces, consumes:** Task 2's `idle`; Task 3's `Panel`, `side_panel`.

**Produces:**

```rust
// watch.rs
#[derive(Default)]
pub struct Watch { pub on: bool, awake_until: f64, mouse: Option<Pos2>, was_fullscreen: bool }
impl Watch {
    pub fn set(&mut self, on: bool, now: f64);          // turning on counts as a movement
    /// Once a frame, before anything is drawn. `stirred`: a click or the wheel. `held`: something keeps the bars.
    /// Returns whether the bars show; always true while off.
    pub fn bars(&mut self, now: f64, mouse: Option<Pos2>, stirred: bool, held: bool) -> bool;
}
// AppState: `watch: Watch`, and `#[cfg(test)] notes: Rect` (what draw_piano_roll returned)
pub(crate) fn toggle_watch(&mut self, ctx: &egui::Context);  // also sends ViewportCommand::Fullscreen
fn dialog_open(&self) -> bool;   // export, benchmark, diagnose, choosing, updater.is_open()

// chrome.rs: `over`: in an Area over the notes instead of a panel
pub fn bar(ctx: &egui::Context, b: &Bar, over: bool) -> (Option<Press>, Rect);
// Press gains Fullscreen. settings_ui::side_panel gains `watching: bool`.
// shots::Hand: `pub commands: Vec<ViewportCommand>` and `pub cursor: egui::CursorIcon` from the last frames' output
```

**Behaviour**

- `bars`: a mouse 3 points or more from where it last counted as moved, or `stirred`, sets `awake_until = now + 2.0`; smaller movements leave the reference point, so a slow drift still counts in the end. Shows while `now < awake_until || held`.
- `held`: a panel, popup or dialog is open, `idle()`, the seek bar is dragged (`slider_override_us` of the frame before), a text field has the focus, or the mouse is on a bar that showed in the frame before (the top 46 or the bottom 34 points).
- While on: the notes' `CentralPanel` is the only panel. Bars, if they show, are `Area`s in the order `Middle`, as the settings over the notes are, `constrain(false)`, as wide as the screen, drawn by the same code as in the panels. `side_panel` lies over the notes at any width, between the bars. Notices start below the top bar when it shows.
- When the bars don't show, `ctx.set_cursor_icon(CursorIcon::None)` is the last thing in the frame.
- F11 toggles, also while a text field has the focus. The "…" menu has "Fullscreen", or "Leave fullscreen", with F11 in the hover.
- Esc leaves only if at the start of the frame nothing loaded or was searched, no popup or dialog was open and no text field had the focus. An open panel doesn't stop it.
- The bar's `window` is `Some(true)` while on, so it shows Restore; `Press::Maximize` then leaves watch mode and `Press::Drag` does nothing.
- If the window itself stops being fullscreen (`viewport().fullscreen` goes from true to false), watch mode is off.

- [ ] **Step 1: Write the failing tests.**

```rust
// watch.rs
#[test] fn bars_hide_after_two_seconds()    // set(true, 10.0): shown at 11.9, hidden at 12.1; held: shown at 60.0; off: always shown
#[test] fn a_jittery_mouse_is_no_movement() // hidden; 1 point back and forth for 5 s: hidden; 1 point further each frame: shown at the third
// shots.rs
#[test] fn watching_hides_the_bars_and_keeps_the_notes() {
    // a song, F11: commands hold Fullscreen(true). `notes` is larger than before
    // right away "Tempo" shows; after 2.1 s it doesn't, cursor == CursorIcon::None
    // `notes` is the same with bars, without, and with the queue open
    // move the mouse 10 points: "Tempo" shows, the cursor is back
    // Space and ArrowRight after hiding: the player gets Pause and Seek, "Tempo" stays hidden
}
#[test] fn an_open_panel_or_menu_keeps_the_bars()   // Ctrl+L, 5 s: "Tempo" shows. Closed, menu open, 5 s: shows. Mouse left on the top bar, 5 s: shows
#[test] fn escape_leaves_last()                     // with a load, then a dialog, then watching: three Escapes end them in that order
#[test] fn the_bars_stay_away_between_songs()       // watching, two songs, bars hidden, end(): hidden in every frame until 1 s after the second plays; with a broken second song too, while its problem shows
#[test] fn without_a_song_the_bars_stay()           // F11 without a song, 5 s: "Open MIDI" and the top bar show
#[test] fn a_window_that_leaves_fullscreen_ends_it() // feed viewport fullscreen Some(true), then Some(false): watch.on is false
// chrome.rs
#[test] fn the_bar_over_the_notes_is_the_same_bar()  // `sweep` with over = true gives the same presses at 560 and 1280 wide
```

- [ ] **Step 2: Run** `cargo test --release --locked` Expected: the new tests fail to compile.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run the tests.**
- [ ] **Step 5: Look at it:** `tools/ui-shot.sh target/shots 1920x1080 - open:<a midi> key:F11 shot:bars wait:3 shot:hidden key:ctrl+L shot:queue`. The keyboard reaches the bottom edge, nothing shows but notes, keyboard and the stats label in `hidden`.
- [ ] **Step 6: Time it:** the step `time:watch` before and after `key:F11`, bars hidden. Expected: no slower than without watch mode.
- [ ] **Step 7: Commit** `Watch mode: fullscreen, with bars that show when the mouse moves`

---

### Task 5: README, and the checks only a real window can do

**Files:** Modify `README.md`.

- [ ] **Step 1:** In the README's list, one line for the queue (several files or a folder, played in order, Ctrl+L) and one for watch mode (F11, bars show when the mouse moves).
- [ ] **Step 2: Ask the user before opening windows**, then together with them check, on DirectX 12 and on Vulkan:
  - F11 and back from a normal and from a maximised window: size, place and state are as before.
  - On a second monitor it fills that one.
  - Dropping several files and a folder from Explorer.
  - Minimised while a song ends: does the next start, or only when the window is back? (See "Known limit".)
- [ ] **Step 3: Measure memory** with their agreement: `kimrashi A B --from <10 s before A's end>` with two big songs, peak working set of the process, against the peak of each opened alone. Expected: no more than the bigger one plus what the allocator keeps (compare: within 10%). Report the three numbers.
- [ ] **Step 4: Commit** `README: watch mode and the queue`
