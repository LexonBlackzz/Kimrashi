<p align="center"><img src="assets/icon.png" width="128" alt="Kimrashi icon"></p>

# Kimrashi

Kimrashi is a MIDI player for Windows and Linux (x64 and ARM) that loads the entire song into memory in a compact packed form (about 0.13 bytes per note in large black MIDIs), then plays and renders it from there with no streaming from disk. It has a GPU-rendered piano roll and is built for black MIDI.

- Plays through [KDMAPI](https://github.com/KeppySoftware/OmniMIDI) (OmniMIDI / any KDMAPI-compatible synth) or a regular MIDI output: any Windows device, any ALSA port on Linux (FluidSynth, TiMidity, ...)
- Loads `.mid` files directly from `.midz`, `.zip`, `.7z`, `.rar`, `.gz`, `.xz`, `.zst` and `.tar` archives, nested
- Parallel MIDI parsing, note skipping when the synth falls behind, tempo control, SVMS telemetry
- Plays several files or a whole folder in order: drop them on the window. The queue (Ctrl+L) lists them to jump, reorder, add and remove; Ctrl+Left and Ctrl+Right change the song
- Watch mode (F11): fullscreen, with the bars only there while the mouse moves
- Headless playback benchmark (see `src/bench.rs`)

## Performance

Load time and memory use on some large black MIDI files (timings include unpacking and parsing, with the file already in Windows' file cache; it is then played entirely from the packed copy in RAM):

Tested on an Intel Core i5-13600KF, 32 GB DDR4-3600 CL16 and a WD Blue SN570 1 TB NVMe SSD.

| File | Notes | File size | Load time | Notes/s | Packed in RAM | Bytes/note | Packed : file |
|---|---|---|---|---|---|---|---|
| DYHTM Community Merge (.xz) | 824.17M | 6.15 GB | 3.03 s | 272M | 98.2 MB | 0.12 | 0.015:1 |
| When ooo 000 isn't home Full (.7z) | 1.18B | 8.81 GB | 2.76 s | 428M | 52.6 MB | 0.04 | 0.006:1 |
| Toilet Story 3 | 224.31M | 1.68 GB | 0.49 s | 460M | 141.5 MB | 0.63 | 0.079:1 |
| The Nuker 3 F3 | 529.41M | 3.95 GB | 0.81 s | 653M | 35.9 MB | 0.07 | 0.008:1 |
| Window | 171.43M | 1.28 GB | 0.20 s | 844M | 54.8 MB | 0.32 | 0.040:1 |

Averaged over these files, the packed copy is about 0.03:1 of the file size (0.006:1 to 0.079:1).

Notes that a track strikes at the same time with the same channel, velocity and length are stored together as one chord, and repeated passages are stored once. Toilet Story 3 has over 30,000 tracks, which is why it packs less well. Big tracks are cut into pieces and loaded on all cores.

## Build

Requires a recent stable [Rust](https://rustup.rs) toolchain.

```
cargo build --release
```

The binary is `target/release/kimrashi.exe`. To use KDMAPI, install OmniMIDI (or SVMS) so `OmniMIDI.dll` is on the loader path; on Linux, put `libOmniMIDI.so` beside the program. Building on Linux needs `libasound2-dev`.

To measure how fast songs load, use `--benchmark-load` with any number of files and folders.
Each song is loaded in a process of its own; `--runs 3` takes the best of three:

```powershell
.\target\release\kimrashi.exe --benchmark-load 'D:\MIDIs' 'song.mid' --runs 3
```

To measure rendering without the synth or vsync, use `--benchmark-render` with a
MIDI path, `polyphony`, or `nps`. It reports advance/build/upload CPU times and a
GPU timestamp for the real note pipeline. `KIM_FRAMELOG` also writes the usual CSV.

```powershell
$env:KIM_FRAMELOG = 'frames.csv'
.\target\release\kimrashi.exe --benchmark-render 'song.mid' --from 104 --frames 180
.\target\release\kimrashi.exe --benchmark-render polyphony --verify
```

`--window` changes the visible seconds. `--verify` compares GPU pixels against the
previous unculled relative-time renderer at three checkpoints; `--verify-every 1`
checks every frame. `precision --window 0.01 --verify` checks a long song near the
32-bit timestamp wrap. See [renderer-performance.md](renderer-performance.md)
for the measurements and culling guarantees.

## Updates

Kimrashi asks GitHub for the latest release once a day when it starts; turn that off under Settings > Loading. When a newer release exists, a button in the top bar shows its notes. "Update now" downloads the new `kimrashi.exe`, checks it against the SHA-256 GitHub publishes for it and against a signature made with the release key built into the program, replaces itself and restarts. `settings.json` stays as it is.

A release is built and signed with `release.ps1` (private key in `%USERPROFILE%\.kimrashi\signing.key`, made once with `kimrashi-sign keygen`). Upload `kimrashi.exe` and `kimrashi.exe.sig`; a release without the signature only offers the release page.

## License

GPL-3, see [LICENSE](LICENSE). The note shader (`shaders/notes.wgsl`) is based on
[Wasabi](https://github.com/BlackMIDIDevs/wasabi), which is GPLv3.
