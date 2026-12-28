# Docked interface

Mockup: [2026-12-28-docked-ui-mockup.html](2026-12-28-docked-ui-mockup.html), tab "2 Docked" (open it in a
browser; it needs the internet for its font). Where this text and the mockup differ, this text wins.

"My call" marks what the user has not decided and can still change. Everything else follows from what they
said, or from the mockup they picked.

## Intent

The user finds the interface bland and says egui "screams vibecoded rust". Kimrashi should look like a
well-made program of its own. Their reference is Maestro (a synth manager: one dark tinted colour, one
accent, bold headings, quiet helper text, line icons, cards); Ableton Live looks "decent" to them.

**Success:** someone who knows egui doesn't recognise it from a screenshot, the notes are the loudest thing
on screen, and nothing got slower.

## Goals

- Every part of the interface around the notes gets the new look, including all dialogs.
- Settings are docked beside the notes, so a change shows at once.
- What a setting does is written under it, not hidden in a hover.
- All five themes recolour everything.

## Non-goals

- The piano roll, the keyboards, the effects and exported videos look as they do today.
- No new features (no recent files, no playlist), no change to what any setting does.
- No other toolkit and no egui upgrade.

## Anti-goals

- Gimmicks. A noodle-bowl theme, a fake hardware synth and a giant note counter were shown and rejected.
- A copy of Maestro: its layout ideas are fine, its red-brown colours and its font (Poppins) are not.
- A slower frame. The interface runs beside songs that already use the whole machine.

## Approaches

1. **Restyle egui's own controls** through its style settings. Least work, but the sliders, dropdowns and
   windows keep their shapes, so it would still be recognised.
2. **Our own controls on egui (picked by the user, and recommended).** egui keeps doing input, focus, text
   and layout; we draw the controls. The piano roll, the GPU code and the HD 4000 fix stay untouched. Cost:
   about ten small controls to write and keep.
3. **Move to Slint**, which Maestro uses. Made for this look, but every window is rewritten, the keyboard,
   glow and confetti (painted with egui) need new drawing code, the notes move to a newer wgpu through an
   interface Slint calls unstable, and the HD 4000 fix would probably be redone.

Layout: the user picked "Docked" over "Pages" (a full page each for Settings, Export and Diagnose).

## Layout

Sizes are in egui points.

```
+------------------------------------------------------------------------------------+
| Open  [||] [#]  Song name  529.4M notes · 35.9 MB     Tempo [- 1.00x +]            |
|                                     Note speed [- 0.30 s +]   ...  (=)   _  []  x  |  46
+-----------------------------------------------------------+------------------------+
| +-------------+                                           | [ Search settings    ] |
| | stats card  |            notes                          | Look Effects Sound ... |
| +-------------+                                           | +--------------------+ |
|                                                           | | View               | |
|                                                           | +--------------------+ |
|                keyboard                                   | | Notes              | |
+-----------------------------------------------------------+------------------------+
| 1:52  =========================O-----------------------------------------    4:31 |  34
+------------------------------------------------------------------------------------+
                                                              372
```

(The top bar is one row; it is drawn as two here only for width.)

### Top bar

Left to right: Open (icon and word), Play/Pause (accent colour), Stop, song name, a short summary (notes and
packed size), then on the right Tempo, Note speed, "...", Settings, and the window buttons.

- Hovering the name shows the full path; hovering the summary shows today's full load details.
- Play and Stop are dimmed without a song. Settings is tinted while the panel is open.
- "..." holds Unload, Export video and Diagnose MIDI. Export and Unload are disabled without a song.
- A waiting update shows as an accent button "Update to v..." before "...", as today.
- It replaces the system's title bar on Windows: drag to move, double-click to maximise, drag any edge to
  resize. **My call:** on Linux the system's title bar stays and ours has no window buttons, because window
  managers differ too much there. Known limit: Windows 11's layout menu when hovering Maximise won't appear;
  Win+arrow keys and dragging to a screen edge must work.

### Seek bar

Time, bar, length. Click or drag to seek, as today: the seek happens on release, and the time follows the
handle while dragging. The song length stays visible while the panel is open.

### Settings panel

- Opens from the button or Ctrl+comma; closes with either. The notes get the remaining width at once,
  without a sliding animation, which would resize the note view many times.
- Search field, five tabs, then cards that scroll. A search shows matching settings from all tabs, in their
  cards, with the tab's name over them. "No settings match." when nothing does.
- Below a window width of 900 it lies over the notes instead of pushing them (my call).
- Settings are saved when the panel closes and on exit, as today.

### Stats

Top left over the notes. The existing three modes stay, with the same defaults:

- **Notes:** a small one-line label with the note count.
- **Compact:** the same label with notes/s, sounding notes and fps.
- **Detailed:** a card. Heading: a dot and the output's name. Rows: Time, Notes/s, Sounding (and the most so
  far), Played, Skipped, Lag, FPS, and one bar. With SVMS the bar is the synth's own load (`load_avg`) and is
  labelled "Synth load". Other synths don't tell, so there it is the time spent handing notes to the synth
  (today's "busy", without the waiting) and is labelled "Sending" (my call).
  With "Synth, player and SVMS timing" on, today's extra numbers follow in the same card, grouped under small
  headings, several to a line as today. The card is never taller than the notes; what doesn't fit scrolls with
  the wheel (my call).

A click on the card or the label switches between Detailed and Compact. The dot is green, and red when lag
is over 100 ms (my call).

### Without a song

The faint bowl from the icon, "Drop a MIDI file here", the kinds of files, and an Open MIDI button. Dragging a
file over the window shows the same message over everything, dimmed.

### Loading, problems

These lie over the notes at the top centre and never change the size of the note view. (Today the loading row makes the
toolbar taller, which resizes the notes.)

- **Loading:** a card with the name, a progress bar, percent, time and Cancel (also Esc). With "Show details
  while loading" on it also has today's detail rows; with it off they show on hover.
- **Problems:** a strip with an icon, the message and Dismiss. Red for errors, yellow for "this file is
  damaged, playing what is there". Loading a song that works clears it.

### Dialogs

Export video, Diagnose, Benchmark, Update and "Pick a file from this archive" stay dialogs with the same
contents and behaviour, in one shared frame: card, bold title, close button, centred, movable. They use the
same controls as the settings.

### Narrow windows

The smallest size stays 560 x 360. As the top bar runs out of room it drops, in this order: the summary, the
words "Tempo" and "Note speed" (hover shows them), the word "Open", then Tempo and Note speed move into "...".
The song name is shortened with "..." throughout. Play, Stop, "...", Settings and the window buttons always
stay. It never wraps onto a second line.

## Settings, by tab

All of today's settings, nothing dropped. A view's own settings and an effect's sliders appear only with that view
or effect, as today. The gap (without collapse stacks) and synth timing (without Detailed) are greyed out, as
today.

| Tab | Card | Settings |
|---|---|---|
| Look | View | the six views as picture tiles; below them the chosen view's own settings (keyboard side and show, far speed, far width, fade) |
| | Notes | direction (Vertical only), shading, key width, hide covered notes, exact PFA rows |
| | Note colours | palette, rainbow steps, custom colours (edit, add, remove, randomize, from image) |
| | Interface | theme, stats, synth timing |
| Effects | Presets | Off, Subtle, Sapphire, Neon, Party |
| | Key glow, Rainbow bar, Confetti | one card each: a switch in the heading, its sliders below while it is on |
| Sound | Output | device, skip notes when the synth falls behind |
| | Fewer notes for the synth | collapse stacks, shortest gap, synth limit |
| | Advanced | SVMS batch API, SVMS direct event pages, KDMAPI long data |
| Loading | Opening files | velocity precision, read every repeated track, play FL projects while loading, details while loading |
| | Updates | check on startup, check now, version |
| Speed | Drawing | sync to display, fps limit, most notes drawn at once |
| | Measuring | write stats to a file (and where), benchmark |

Effects only work in the Vertical view. In another view the tab says so and offers "Switch to Vertical".

Each setting has a short name and at most two lines of explanation, in plain words. Where today's hover text
says more than fits, it stays as a hover. Names and values in `settings.json` don't change, so existing files
keep working.

## Look

### Colours

One tint for every surface, one accent. The accent is only for: the play button, the main button of a dialog,
switches that are on, filled parts of sliders and bars, and the chosen view. It is never used for text blocks.

| | background | bar | card | control | control, hovered | line | text | quiet text | accent | chosen | on accent |
|---|---|---|---|---|---|---|---|---|---|---|---|
| Dark | 0f0e12 | 17151b | 1b1920 | 292630 | 35313e | 2c2933 | f4f0e8 | a29ca9 | f5b400 | 3b2d0b | 1b1503 |
| Forest | 08100b | 0f1a13 | 132018 | 1e3026 | 284033 | 21352a | eff6f0 | 94ab9b | 5fd08a | 143d25 | 04160a |
| Midnight | 0a0c16 | 111420 | 161a2a | 22283f | 2d3553 | 262d45 | eff1fb | 98a1c0 | 86a1ff | 1f2c60 | 070c22 |
| Rose | 11080c | 1b0f14 | 21141a | 341f29 | 452a37 | 38222c | fbf0f4 | b798a4 | f27a9f | 4d1b2e | 22040e |
| Light | e6e4e9 | f6f5f8 | ffffff | e9e6ed | dcd8e2 | d9d5df | 1d1b22 | 645e6c | e0a000 | fbe8b4 | 1b1503 |

Charcoal and yellow come from the icon. The note area stays dark in every theme, Light included. Cards over
the notes are opaque, so they can be read over any song. Shades may be adjusted when something is hard to
read on screen; text keeps a contrast of at least 4.5:1.

### Type and icons

- **Figtree** (SIL Open Font License), inside the program, with its licence file in `assets`. Weights 500, 650
  and 800, or the nearest. egui can't pick a weight from a variable font, so each is a font file of its own.
- Titles 18 to 20, card headings 16, text 15, explanations 13. Not smaller.
- Numbers that change while playing must not make the text around them move.
- Song names in Chinese, Japanese and Korean must still show on Windows. (On Linux they don't today, and
  that stays out of this work.) The player adds Windows' fonts for them on a second thread by replacing the whole font list, so ours has to be in that list too.
- One set of line icons, all of the same thickness. No emoji.

### Shape

Corners: cards 11, buttons 8, switches round. No outlines around cards, no shadows, no gradients. Hover
changes at once; only the switch's knob moves (about 0.1 s). A visible ring on what has keyboard focus.

## Controls to build

Button (with icon, icon only, main, quiet), switch, choice between a few (segments), view tile, slider,
stepper, dropdown, text field, colour swatch, card, progress bar, tabs, menu, seek bar.

- **Stepper** (tempo, note speed, gap, fps limit, notes limit): minus and plus, drag the number sideways, or
  click it and type. Double-click resets tempo to 1.00x. Tempo and note speed keep their ranges (0.1 to 20x, 0.01 to
  12 s). One press moves to the next round value, about 5 to 10% away (my call).
- **Colour swatch** opens egui's colour picker; that may keep egui's look.
- Every control works with Tab, Enter and Space, and tells screen readers its name and value, as egui's own do.
- The shortcuts stay: Space, Ctrl+O, Esc, left and right arrows, Ctrl+comma. As today, a control that has the
  focus gets the keys first: Space presses it and the arrows move it. So that this never surprises anyone
  using the mouse, only Tab gives a control the focus; clicking one doesn't, and Space then still plays or
  pauses. A text field takes the focus when clicked, and gives it back on Enter, Esc or a click elsewhere.

## Constraints

- egui 0.32.3 and the patched `vendor/egui-wgpu` stay. Everything is drawn with egui's shapes, text and
  textures, so it takes the same path that already works on the HD 4000 (OpenGL, no texture sampling).
- No new dependency unless there is no reasonable way without it.
- The note view keeps its size unless the window or the panel changes. Resizing it rebuilds its row cache.
- Windows and Linux, x64 and ARM.
- The working tree has unfinished loading work that also touches `src/ui.rs` and `src/main.rs` (the "damaged
  file" messages). It must be committed before this starts, and its messages carried over.

## Checks

- Tests for what isn't drawing: the stepper's round values and limits, the search, what the top bar drops at
  which width, and that an old `settings.json` still loads.
- The existing tests pass, and `--benchmark-render ... --verify` still gives the same picture.
- Frame time with `KIM_FRAMELOG`, before and after, on a dense song and with the panel both closed and open,
  also limited to 2 efficiency cores. Not measurably slower with the panel closed.
- Looked at on screen: all five themes; 560 x 360, 1280 x 720 and maximised; 100% and 150% scaling; each
  dialog; loading, an error, a damaged file; a Japanese song name.
- On Windows: move, resize from every edge and corner, maximise, restore, minimise, snap with Win+arrows,
  drop a file, two monitors.
- The tester with the HD 4000 looks at it before a release.

## Left to the builder

How the code is split up (`src/ui.rs` is already 1800 lines, so new files make sense), how the icons are drawn,
how numbers are kept steady, exact paddings, and the order of the work, as long as the player can be used
after every step.
