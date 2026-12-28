//! `--benchmark-render <file|polyphony|nps|held|precision> [--from seconds] [--frames n]`
//! ` [--window seconds] [--verify]`
//! Runs the real decode/build/upload/draw path at 1920x900, with a five-second
//! window and deterministic 60 Hz song time. GPU times exclude fences/readback;
//! frame budget is CPU advance + build + upload + GPU draw. No synth or vsync.

use std::{future::Future, io::Cursor, path::PathBuf, sync::Arc, task::{Context, Poll, Wake, Waker}, time::{Duration, Instant}};
use eframe::wgpu;
use crate::{gpu, parser::{MidiFile, Plain, Progress}, song::{SongData, TempoMap}, FrameLog, FrameTimes, VisibleNotes, VisualSong};

fn block_on<T>(future: impl Future<Output = T>) -> T {
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark { fn wake(self: Arc<Self>) { self.0.unpark(); } }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::park(),
        }
    }
}

fn vlv(out: &mut Vec<u8>, mut value: u32) {
    let mut bytes = [0u8; 5];
    bytes[4] = (value & 127) as u8;
    let mut i = 4;
    value >>= 7;
    while value != 0 { i -= 1; bytes[i] = (value & 127) as u8 | 128; value >>= 7; }
    out.extend_from_slice(&bytes[i..]);
}

/// Long overlapping notes versus short, rapidly entering notes, on 32 tracks.
fn generated(polyphony: bool) -> Arc<SongData> {
    let mut file = b"MThd\0\0\0\x06\0\x01\0\x20".to_vec();
    file.extend_from_slice(&5000u16.to_be_bytes()); // 100 us per tick
    for track in 0..32u8 {
        let count = if polyphony { 50_000 } else { 100_000 };
        let mut body = Vec::new();
        for i in 0..count {
            vlv(&mut body, 1);
            body.extend_from_slice(&[0x90 | (track & 15), 21 + (i % 88) as u8, 100]);
            if !polyphony && i >= 48 {
                body.extend_from_slice(&[0, 0x80 | (track & 15), 21 + ((i - 48) % 88) as u8, 0]);
            }
        }
        if polyphony { vlv(&mut body, 100_000); } else { vlv(&mut body, 1); }
        // End every outstanding note; the first delta was written above.
        let first = if polyphony { 0 } else { count - 48 };
        for i in first..count {
            if i != first { vlv(&mut body, 0); }
            body.extend_from_slice(&[0x80 | (track & 15), 21 + (i % 88) as u8, 0]);
        }
        body.extend_from_slice(&[0, 0xff, 0x2f, 0]);
        file.extend_from_slice(b"MTrk");
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend(body);
    }
    let midi = Arc::new(MidiFile::parse_stream(Box::new(Plain(Cursor::new(file))), 127, &Progress::default()).unwrap());
    let tempo = Arc::new(TempoMap::from_midi(&midi));
    Arc::new(SongData { path: String::new(), midi, tempo, load_time: Duration::ZERO, seek: Default::default() })
}

/// ~100k notes held at once at only 1000 notes/s: random pitch, lengths of 50-150 s, 32 tracks.
fn held() -> Arc<SongData> {
    let mut file = b"MThd\x00\x00\x00\x06\x00\x01\x00 ".to_vec();
    file.extend_from_slice(&5000u16.to_be_bytes()); // 100 us per tick
    let mut seed = 12345u64;
    let mut events: Vec<Vec<(u64, [u8; 3])>> = vec![Vec::new(); 32];
    for i in 0..200_000u64 {
        seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
        let (track, key) = ((i % 32) as usize, 21 + (seed % 88) as u8);
        let start = i * 10; // 1 ms
        let end = start + 500_000 + (seed >> 8) % 1_000_000;
        events[track].push((start, [0x90 | track as u8 & 15, key, 100]));
        events[track].push((end, [0x80 | track as u8 & 15, key, 0]));
    }
    for ev in &mut events {
        ev.sort_by_key(|e| (e.0, e.1[0] >> 4)); // offs (8) before ons (9) at a tick
        let mut body = Vec::new();
        let mut last = 0;
        for (tick, msg) in ev.iter() {
            vlv(&mut body, (tick - last) as u32);
            last = *tick;
            body.extend_from_slice(msg);
        }
        body.extend_from_slice(&[0, 0xff, 0x2f, 0]);
        file.extend_from_slice(b"MTrk");
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend(body);
    }
    let midi = Arc::new(MidiFile::parse_stream(Box::new(Plain(Cursor::new(file))), 127, &Progress::default()).unwrap());
    let tempo = Arc::new(TempoMap::from_midi(&midi));
    Arc::new(SongData { path: String::new(), midi, tempo, load_time: Duration::ZERO, seek: Default::default() })
}

/// Twelve million notes in five milliseconds, following ten seconds of music.
fn wall() -> Arc<SongData> {
    let mut file = b"MThd\0\0\0\x06\0\x01\0\x40".to_vec();
    file.extend_from_slice(&5000u16.to_be_bytes());
    let mut seed = 12345u64;
    for track in 0..64u8 {
        let mut events = Vec::with_capacity(376_000);
        for i in 0..1000u32 {
            let tick = i * 100;
            let key = 21 + (i % 88) as u8;
            events.push((tick, [0x90 | (track & 15), key, 100]));
            events.push((tick + 40, [0x80 | (track & 15), key, 0]));
        }
        for i in 0..187_500u32 {
            seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
            let tick = 100_000 + i / 3750;
            let key = 21 + (seed % 88) as u8;
            let end = tick + 100 + ((seed >> 8) % 50_000) as u32;
            events.push((tick, [0x90 | (track & 15), key, 100]));
            events.push((end, [0x80 | (track & 15), key, 0]));
        }
        events.sort_by_key(|e| (e.0, e.1[0] >> 4));
        let mut body = Vec::new();
        let mut last = 0;
        for (tick, msg) in events {
            vlv(&mut body, tick - last);
            last = tick;
            body.extend_from_slice(&msg);
        }
        body.extend_from_slice(&[0, 0xff, 0x2f, 0]);
        file.extend_from_slice(b"MTrk");
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend(body);
    }
    let midi = Arc::new(MidiFile::parse_stream(Box::new(Plain(Cursor::new(file))), 127, &Progress::default()).unwrap());
    let tempo = Arc::new(TempoMap::from_midi(&midi));
    Arc::new(SongData { path: String::new(), midi, tempo, load_time: Duration::ZERO, seek: Default::default() })
}

/// Very old notes ending in a close zoom, across the low timestamp word's wrap.
fn precision_song(from_us: u64) -> Arc<SongData> {
    let mut file = b"MThd\0\0\0\x06\0\x01\0\x03".to_vec();
    file.extend_from_slice(&5000u16.to_be_bytes());
    for (track, end) in [from_us + 10_000, from_us + 343_333, from_us + 3_326_667].into_iter().enumerate() {
        let mut body = vec![0, 0x90 | track as u8, 60, 100];
        vlv(&mut body, (end / 100) as u32);
        body.extend_from_slice(&[0x80 | track as u8, 60, 0, 0, 0xff, 0x2f, 0]);
        file.extend_from_slice(b"MTrk");
        file.extend_from_slice(&(body.len() as u32).to_be_bytes());
        file.extend(body);
    }
    let midi = Arc::new(MidiFile::parse_stream(Box::new(Plain(Cursor::new(file))), 127, &Progress::default()).unwrap());
    let tempo = Arc::new(TempoMap::from_midi(&midi));
    Arc::new(SongData { path: String::new(), midi, tempo, load_time: Duration::ZERO, seek: Default::default() })
}

/// `--benchmark-load <file>`: a once-a-second timeline of a load's progress counters.
fn load_timeline(path: &str) {
    use std::sync::atomic::Ordering::Relaxed;
    let progress = Arc::new(Progress::default());
    let (p, file) = (progress.clone(), path.to_owned());
    let start = Instant::now();
    let job = std::thread::spawn(move || SongData::load(&file, 127, &p).map(|s| {
        let m = &s.midi;
        let refs: usize = m.tracks.iter().map(|t| t.len()).sum();
        // (identical tracks share their list)
        let distinct: std::collections::HashMap<*const u32, usize> = m.tracks.iter().map(|t| (t.as_ptr(), t.len())).collect();
        let distinct_refs: usize = distinct.values().sum();
        println!("store={:.0}MB chunks={} ({:.0}MB) refs={} ({:.0}MB), distinct track lists={} ({:.0}MB of refs), tempos={}",
            m.store.len() as f64 / 1e6, m.chunks.len(), (m.chunks.len() * 16) as f64 / 1e6, refs, (refs * 4) as f64 / 1e6,
            distinct.len(), (distinct_refs * 4) as f64 / 1e6, m.tempos.events());
        (m.tracks.len(), m.note_count, m.packed_bytes())
    }));
    let mb = |n: u64| n as f64 / 1e6;
    while !job.is_finished() {
        std::thread::sleep(Duration::from_secs(1));
        let l = |a: &std::sync::atomic::AtomicU64| a.load(Relaxed);
        println!("{:>5.1}s read={:.0}MB midi={:.0}MB tracks={}/{} notes={}M trusted={} scan={:.0}MB live={}M layers={}",
            start.elapsed().as_secs_f64(), mb(l(&progress.bytes)), mb(l(&progress.midi_bytes) + l(&progress.live_bytes)), l(&progress.tracks_done), l(&progress.tracks_total),
            l(&progress.notes) / 1_000_000, l(&progress.trusted_tracks), mb(l(&progress.scan_done)), l(&progress.live_notes) / 1_000_000,
            progress.layers.lock().unwrap());
    }
    let (tracks, notes, packed) = job.join().unwrap().unwrap();
    println!("loaded in {:.1}s: {tracks} packed tracks, {notes} notes, {:.0}MB packed", start.elapsed().as_secs_f64(), mb(packed));
}

/// The songs in `paths`: files as they are, folders with everything below them, by name.
fn songs_in(paths: &[PathBuf]) -> Vec<PathBuf> {
    let song = |p: &PathBuf| p.is_dir() || p.extension().is_some_and(|x| crate::archive::EXTENSIONS.iter().any(|e| x.eq_ignore_ascii_case(e)));
    paths.iter().flat_map(|p| {
        if !p.is_dir() { return vec![p.clone()]; }
        let mut inside: Vec<_> = std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).filter(song).collect();
        inside.sort();
        songs_in(&inside)
    }).collect()
}

/// The memory of this process alone in bytes: the most it had, and what it has now.
fn own_memory() -> (u64, u64) {
    #[cfg(windows)]
    unsafe {
        use winapi::um::{processthreadsapi::GetCurrentProcess, psapi::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS}};
        let mut m: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        GetProcessMemoryInfo(GetCurrentProcess(), &mut m, std::mem::size_of_val(&m) as u32);
        (m.PeakPagefileUsage as u64, m.PagefileUsage as u64)
    }
    #[cfg(not(windows))]
    {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let kb = |name: &str| status.lines().find_map(|l| l.strip_prefix(name)?.trim().strip_suffix(" kB")?.parse::<u64>().ok()).unwrap_or(0);
        (kb("VmHWM:") << 10, kb("VmRSS:") << 10)
    }
}

/// `--benchmark-load-once <file>`: load it and print the numbers of a row in `load_many`'s table.
fn load_once(path: &str) {
    let start = Instant::now();
    match SongData::load(path, 127, &Progress::default()) {
        Ok(song) => {
            let (time, m, (most, now)) = (start.elapsed().as_secs_f64(), &song.midi, own_memory());
            println!("{time} {} {} {} {most} {now}", m.file_bytes, m.note_count, m.packed_bytes());
        }
        Err(e) => println!("{e}"),
    }
}

/// `--benchmark-load <files and folders...> [--runs n]`: how long each song takes to load (the best
/// of `n`) and the memory that takes. Each load is a process of its own: none finds the memory of
/// the one before it, and one that fails doesn't end the rest.
fn load_many(paths: &[PathBuf], runs: usize) {
    let songs = songs_in(paths);
    println!("{:>9} {:>9} {:>7} {:>10} {:>9} {:>8} {:>8}  song", "seconds", "MIDI MB", "GB/s", "M notes", "packed MB", "most MB", "then MB");
    let (mut sum, mut slow, mut failed) = ([0f64; 3], Vec::new(), 0);
    for song in &songs {
        let name = song.file_name().unwrap_or(song.as_os_str()).to_string_lossy();
        let mut best: Option<Vec<f64>> = None;
        let mut why = String::new();
        for _ in 0..runs.max(1) {
            let out = std::process::Command::new(std::env::current_exe().unwrap()).arg("--benchmark-load-once").arg(song)
                .env("KIM_NO_SEEK_INDEX", "1").output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let row: Vec<f64> = text.split(' ').map_while(|v| v.parse().ok()).collect();
            if row.len() != 6 { why = if text.is_empty() { format!("ended with {}", out.status) } else { text }; break; }
            if best.as_ref().is_none_or(|b| row[0] < b[0]) { best = Some(row); }
        }
        let Some(b) = best else { failed += 1; println!("   failed: {name}: {why}"); continue };
        println!("{:>9.3} {:>9.1} {:>7.2} {:>10.2} {:>9.1} {:>8.0} {:>8.0}  {name}", b[0], b[1] / 1e6, b[1] / 1e9 / b[0], b[2] / 1e6, b[3] / 1e6, b[4] / 1e6, b[5] / 1e6);
        for k in 0..3 { sum[k] += b[k]; }
        slow.push((b[0], name.into_owned()));
    }
    println!("{} songs in {:.2} s: {:.1} GB of MIDI, {:.1} M notes{}", slow.len(), sum[0], sum[1] / 1e9, sum[2] / 1e6, if failed > 0 { format!("; {failed} failed") } else { String::new() });
    slow.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (time, name) in slow.iter().take(5) { println!("  slowest: {time:.3} s  {name}"); }
}

#[cfg(test)]
mod tests {
    #[test]
    fn folders_give_the_songs_in_them() {
        let dir = std::env::temp_dir().join(format!("kimrashi_songs_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("b")).unwrap();
        for f in ["c.mid", "a.MID.xz", "b/x.7z", "notes.txt", "none"] { std::fs::write(dir.join(f), "").unwrap(); }
        let odd = dir.join("notes.txt");
        let found = super::songs_in(&[dir.clone(), odd.clone()]);
        std::fs::remove_dir_all(&dir).unwrap();
        // (A file that was asked for is tried whatever it is called.)
        assert_eq!(found, [dir.join("a.MID.xz"), dir.join("b/x.7z"), dir.join("c.mid"), odd]);
    }
}

pub fn run_from_args() -> bool {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--benchmark-load-once") {
        load_once(&args[i + 1]);
        return true;
    }
    if let Some(i) = args.iter().position(|a| a == "--benchmark-load") {
        let paths: Vec<PathBuf> = args[i + 1..].iter().take_while(|a| !a.starts_with("--")).map(PathBuf::from).collect();
        let runs = args.iter().position(|a| a == "--runs").map(|i| args[i + 1].parse().expect("--runs needs a number"));
        match &paths[..] {
            [] => panic!("--benchmark-load needs files or folders"),
            [one] if runs.is_none() && !one.is_dir() => load_timeline(&args[i + 1]),
            _ => load_many(&paths, runs.unwrap_or(1)),
        }
        return true;
    }
    let Some(i) = args.iter().position(|a| a == "--benchmark-render") else { return false };
    let Some(input) = args.get(i + 1) else { panic!("--benchmark-render needs a file, polyphony, or nps") };
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let from_us = value("--from").map_or(if input == "precision" { (1u64 << 32) - 5000 } else { 3_000_000 }, |s| crate::bench::parse_time(s).unwrap());
    let speed = value("--window").map_or(5.0, |s| s.parse::<f32>().unwrap()).clamp(0.01, 15.0);
    let future_us = (speed * 1e6) as u64;
    let frames = value("--frames").map_or(180, |s| s.parse::<usize>().unwrap());
    assert!(frames > 0, "--frames must be positive");
    let verify = args.iter().any(|a| a == "--verify");
    let verify_every = value("--verify-every").map(|s| s.parse::<usize>().unwrap().max(1));
    let song = match input.as_str() {
        "wall" => wall(), "polyphony" => generated(true), "nps" => generated(false), "held" => held(), "precision" => precision_song(from_us),
        path => SongData::load(path, 127, &Progress::default()).unwrap(),
    };
    println!("packed_tracks={}, distinct_render_tracks={}", song.midi.tracks.len(),
        crate::render_tracks(&song).iter().filter(|&&enabled| enabled).count());
    gpu::backends(Default::default()); // (before any other use of the GPU, see there)
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
    // `KIM_ADAPTER=<part of a name>` as in the app (e.g. "Basic Render" for WARP).
    let adapter = match std::env::var("KIM_ADAPTER") {
        Ok(name) => instance.enumerate_adapters(wgpu::Backends::all()).into_iter()
            .find(|a| a.get_info().name.contains(&name)).expect("KIM_ADAPTER matches no adapter"),
        // A real GPU before WARP: wgpu's default pick took WARP (DX12) over an HD 4000 that only has OpenGL.
        Err(_) => instance.enumerate_adapters(wgpu::Backends::all()).into_iter()
            .find(|a| a.get_info().device_type != wgpu::DeviceType::Cpu)
            .unwrap_or_else(|| block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).unwrap()),
    };
    println!("Renderer benchmark: {input}, from {:.3}s, {frames} frames, 1920x900, piano, bordered, {speed}s window\nGPU: {}", from_us as f64 / 1e6, adapter.get_info().name);
    assert!(adapter.features().contains(wgpu::Features::TIMESTAMP_QUERY), "GPU timestamp queries unavailable");
    let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: wgpu::Features::TIMESTAMP_QUERY,
        required_limits: adapter.limits(), ..Default::default()
    })).unwrap();
    let mut renderer = gpu::RenderBenchmark::new(device, queue, 1920, 900);
    let visual = VisualSong::new(song);
    let mut visible = VisibleNotes::default();
    visible.set_max_instances(value("--max-instances").map_or(1_048_576, |s| s.parse().unwrap()));
    visible.set_collapse(!args.iter().any(|a| a == "--no-collapse-overlaps"));
    // --pfa-exact: notes under half a row are not drawn (`Settings::pfa_exact_rows`).
    let row_mode = if args.iter().any(|a| a == "--pfa-exact") { 2 } else { 1 };
    visible.row_mode = row_mode;
    renderer.row_mode = row_mode;
    let mut reference_readers = vec![crate::Place::default(); visual.data.midi.tracks.len()];
    let mut reference_window = Vec::new();
    let mut instances = Arc::new(gpu::InstanceRing::default());
    let mut keys = [gpu::KeyPosition::zeroed(); 256];
    use bytemuck::Zeroable;
    let columns = crate::key_columns(true, visual.pitch_min, visual.pitch_max);
    for p in visual.pitch_min..=visual.pitch_max {
        keys[p as usize].left = columns[p as usize].0;
        keys[p as usize].right = columns[p as usize].1;
    }
    let mut log = FrameLog::from_env();
    let mut sums = [Duration::ZERO; 8];
    let mut build_parts = [Duration::ZERO; 4];
    let mut hitches = Vec::new();
    let mut row_counts = [0usize; 2];
    let mut budgets = Vec::new();
    let mut counts = (0usize, 0usize);
    let mut initial = Duration::ZERO;
    // --paced: wall-clock 60 Hz like the app, so the decode worker gets real time to run ahead.
    let paced = args.iter().any(|a| a == "--paced");
    let mut paced_since = Instant::now();
    // KIM_BENCH_HZ: frames per second of song time (and of wall time with --paced), 60 by default.
    let hz: u64 = std::env::var("KIM_BENCH_HZ").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
    for f in 0..frames + 20 {
        let now = crate::snap_to_row(from_us + f as u64 * 1_000_000 / hz, speed, 900);
        let end = now + future_us;
        let t0 = Instant::now();
        visible.set_snap(Some(crate::RowGrid::new(speed, 900, row_mode)), true);
        visible.advance(&visual.data, now, end, future_us / 900);
        let t1 = Instant::now();
        crate::build_note_instances(&visual, &mut visible, now, end, speed, 900, true, crate::Perspective::OFF, &mut instances);
        let build = t1.elapsed();
        let cpu = t0.elapsed();
        let (upload, gpu) = renderer.frame(&instances, &keys, speed, now);
        let times = FrameTimes { advance: visible.timing, build, instances: instances.len(), decoded: visible.last_batch, ..Default::default() };
        if let Some(log) = &mut log { log.record(cpu, &times); }
        if verify_every.is_some_and(|every| f % every == 0) || (verify && (f == 0 || f == 20 || f == frames + 19)) {
            let pixels = renderer.pixels();
            reference_window.retain(|n: &crate::NoteSegment| n.end_us + crate::NOTE_HOLD_MICROS > now);
            reference_window.extend(crate::decode_notes(&visual.data, &mut reference_readers, now, end).notes);
            let reference = reference_instances(&visual, &reference_window, now, end);
            renderer.reference_frame(&reference, &keys, speed, now);
            let expected = renderer.pixels();
            let different = pixels.chunks_exact(4).zip(expected.chunks_exact(4)).filter(|(a, b)| a != b).count();
            if std::env::var_os("VERIFY_REPORT").is_some() {
                // Flattened pieces differ from the painter in the 8 rows at either window edge (clamped
                // quads outline and darken there) and where a very short note covers a border.
                let inside = pixels.chunks_exact(4).zip(expected.chunks_exact(4)).enumerate()
                    .filter(|(i, (a, b))| a != b && (8..892).contains(&(i / 1920))).count();
                // Same hue: the same note, its border or thin darkening differing (edges of clamped quads).
                let hue = |c: &[u8]| { let m = c[..3].iter().copied().max().unwrap().max(1) as f32; [c[0] as f32 / m, c[1] as f32 / m, c[2] as f32 / m] };
                let shaded = pixels.chunks_exact(4).zip(expected.chunks_exact(4)).filter(|(a, b)| a != b && hue(a).iter().zip(hue(b)).all(|(x, y)| (x - y).abs() < 0.08)).count();
                println!("frame {f}: {different} pixels differ, {inside} away from the window edges, {shaded} only in shading");
                continue;
            }
            assert_eq!(different, 0, "GPU pixels differ from the original unculled relative-time renderer at frame {f}");
            println!("frame {f}: GPU pixels equal ({}, reference {} instances)", instances.len(), reference.len());
        }
        if f == 0 {
            initial = cpu;
            println!("initial_parts_ms: retain={:.3}, decode={:.3}, sort={:.3}, cull={:.3}, build={:.3}",
                times.advance.retain.as_secs_f64() * 1e3, times.advance.decode.as_secs_f64() * 1e3,
                times.advance.sort.as_secs_f64() * 1e3, times.advance.cull.as_secs_f64() * 1e3, build.as_secs_f64() * 1e3);
        }
        if paced {
            if f == 0 { paced_since = Instant::now(); }
            else if let Some(wait) = Duration::from_micros(f as u64 * 1_000_000 / hz).checked_sub(paced_since.elapsed()) { std::thread::sleep(wait); }
        }
        if f >= 20 && cpu.as_secs_f64() > 0.025 {
            let b = visible.build_profile.map(|d| (d.as_secs_f64() * 1e3 * 10.0).round() / 10.0);
            hitches.push(format!("f{f} dec={:.1} cull={:.1} cpu={:.1} adv={:.1} keys={} rows={} bits={} pack={} retire={} cap={} reused/queried={:?}", visible.timing.decode.as_secs_f64()*1e3, visible.timing.cull.as_secs_f64()*1e3, cpu.as_secs_f64()*1e3, (t1-t0).as_secs_f64()*1e3, b[0], b[1], b[2], b[3], b[4], b[5], visible.row_counts));
        }
        if f < 20 { continue; }
        let a = visible.timing;
        let values = [a.retain, a.decode, a.sort, a.cull, build, upload, gpu, cpu + upload + gpu];
        for (sum, v) in sums.iter_mut().zip(values) { *sum += v; }
        for (sum, v) in build_parts.iter_mut().zip(visible.build_profile) { *sum += v; }
        for (sum, v) in row_counts.iter_mut().zip(visible.row_counts) { *sum += v; }
        budgets.push(values[7].as_secs_f64() * 1e3);
        counts.0 = counts.0.max(instances.len()); counts.1 += visible.last_batch;
    }
    if let Some(log) = &mut log { log.flush(); }
    for h in &hitches { println!("{h}"); }
    let ms = |d: Duration| d.as_secs_f64() * 1e3 / frames as f64;
    budgets.sort_by(f64::total_cmp);
    println!("initial_decode_build_ms={:.3}, max_instances={}, new_per_frame={}", initial.as_secs_f64() * 1e3, counts.0, counts.1 / frames);
    println!("build_parts_ms: keyboard={:.4}, rows={:.4}, bitset={:.4}, packing={:.4}",
        ms(build_parts[0]), ms(build_parts[1]), ms(build_parts[2]), ms(build_parts[3]));
    println!("rows_per_frame: reused={} queried={}", row_counts[0] / frames, row_counts[1] / frames);
    let u = gpu::take_upload();
    println!("upload_parts_ms (all frames): slots_or_grid={:.4}, bytes={}", u.slots.as_secs_f64() * 1e3 / (frames + 20) as f64, u.bytes / (frames + 20) as u64);
    println!("retain_ms,decode_ms,sort_ms,cull_ms,build_ms,upload_ms,gpu_ms,frame_budget_ms,p95_ms,p99_ms,worst_ms");
    println!("{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4}", ms(sums[0]), ms(sums[1]), ms(sums[2]), ms(sums[3]), ms(sums[4]), ms(sums[5]), ms(sums[6]), ms(sums[7]), budgets[(frames * 95 / 100).min(frames - 1)], budgets[(frames * 99 / 100).min(frames - 1)], budgets[frames - 1]);
    true
}

fn reference_instances(song: &VisualSong, window: &[crate::NoteSegment], now: u64, end: u64) -> Arc<gpu::InstanceRing> {
    // Keep the original loop and byte layout independent of pixel selection.
    Arc::new(gpu::InstanceRing::from_ordered((0..2).flat_map(|pass| window.iter().rev()
        .filter(move |n| crate::is_black_key(n.pitch) == (pass == 0)))
        .filter(|n| n.start_us < end && n.end_us + crate::NOTE_HOLD_MICROS > now)
        .map(|note| {
            let color = song.color_for(note);
            let packed = note.pitch as u32 | ((color.r() as u32) << 24) | ((color.g() as u32) << 16) | ((color.b() as u32) << 8);
            gpu::NoteInstance {
                start_us: [((note.start_us as i64 - now as i64) as f32 / 1e6).to_bits(),
                    ((note.end_us - note.start_us) as f32 / 1e6).max(0.000_1).to_bits()],
                len: f32::from_bits(packed), key_color: 1,
            }
        })))
}

/// `--benchmark-seek <file> --jumps m:ss,m:ss,... [--window seconds] [--frames n] [--verify]`
/// Plays `frames` frames at 60 Hz from each jump target in turn, as a seek would, and times the
/// first frame. `--verify` replays each target from a cold start and compares the instances.
pub fn run_seek_from_args() -> bool {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let Some(i) = args.iter().position(|a| a == "--benchmark-seek") else { return false };
    let path = args.get(i + 1).expect("--benchmark-seek needs a file");
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1));
    let jumps: Vec<u64> = value("--jumps").expect("--jumps m:ss,m:ss,...").split(',')
        .map(|s| crate::bench::parse_time(s).unwrap()).collect();
    let speed = value("--window").map_or(0.25, |s| s.parse::<f32>().unwrap()).clamp(0.01, 15.0);
    let frames = value("--frames").map_or(60, |s| s.parse::<usize>().unwrap()).max(2);
    let verify = args.iter().any(|a| a == "--verify");
    if args.iter().any(|a| a == "--no-index") { std::env::set_var("KIM_NO_SEEK_INDEX", "1"); }
    let started = Instant::now();
    let visual = VisualSong::new(SongData::load(path, 127, &Progress::default()).unwrap());
    println!("loaded in {:.1} s, {} packed tracks", started.elapsed().as_secs_f64(), visual.data.midi.tracks.len());
    if visual.data.midi.note_count >= crate::seek::MIN_NOTES && !args.iter().any(|a| a == "--no-index") {
        let built = Instant::now();
        while visual.data.seek.get().is_none() && built.elapsed() < Duration::from_secs(300) { std::thread::sleep(Duration::from_millis(50)); }
        println!("seek index: {} after {:.1} s", visual.data.seek.get().map_or("not built".into(), |i| i.summary()), built.elapsed().as_secs_f64());
    }
    let (mut visible, mut instances) = (VisibleNotes::default(), Arc::new(gpu::InstanceRing::default()));
    for (n, &target) in jumps.iter().enumerate() {
        let (first, worst) = play_from(&visual, &mut visible, &mut instances, target, frames, speed);
        let tick = visual.data.tempo.time_to_tick(target);
        let audio = {
            let t = Instant::now();
            let res = crate::player::Cursor::seek(&visual.data, tick);
            (t.elapsed().as_secs_f64() * 1e3, res)
        };
        let mut line = format!("jump {n} to {}: first frame {first:.1} ms, slowest after {worst:.1} ms, {} instances",
            crate::format_timestamp(target), instances.len());
        line += &format!(" | audio seek {:.0} ms", audio.0);
        if verify {
            let t = Instant::now();
            let plain = crate::player::Cursor::seek_from(&visual.data, tick, None);
            line += &format!(" (from the start {:.0} ms, same state: {})", t.elapsed().as_secs_f64() * 1e3, audio.1.same_as(&plain));
        }
        if verify {
            let (mut cold, mut ring) = (VisibleNotes::default(), Arc::new(gpu::InstanceRing::default()));
            // Cold start from the file's beginning: the same song without its seek index.
            let plain = VisualSong::new(Arc::new(SongData { path: String::new(), midi: visual.data.midi.clone(),
                tempo: visual.data.tempo.clone(), load_time: Duration::ZERO, seek: Default::default() }));
            let (first, worst) = play_from(&plain, &mut cold, &mut ring, target, frames, speed);
            // A note running past the window is cut where the worker's latest chunk ended, which
            // differs between runs; the picture inside the window does not.
            let edge = target + (frames as u64 - 1) * 1_000_000 / 60 + (speed * 1e6) as u64;
            let (a, b): (Vec<_>, Vec<_>) = (instances.iter().map(|i| inside(i, edge)).collect(), ring.iter().map(|i| inside(i, edge)).collect());
            let differ = a.iter().zip(&b).filter(|(x, y)| x != y).count();
            line += &format!(" | cold start {first:.1} / {worst:.1} ms, {} instances, differ from cold: {differ}", ring.len());
            if a.len() != b.len() || differ > 0 {
                line += &format!("\n  first differences: {:?}", a.iter().zip(&b).filter(|(x, y)| x != y).take(3).collect::<Vec<_>>());
            }
        }
        println!("{line}");
    }
    true
}

/// What an instance draws inside the window ending at `edge`: start, end (None if cut by the edge), colour.
fn inside(i: &gpu::NoteInstance, edge: u64) -> (u64, Option<u64>, u32, u16) {
    let start = i.start_us[0] as u64 | (i.start_us[1] as u64 & 0xFFFF) << 32;
    let end = start + (i.len.abs() as f64 * 1e6).round() as u64;
    (start, (end < edge).then_some(end), i.key_color, (i.start_us[1] >> 16) as u16)
}

/// Frames at 60 Hz from `from`; the first frame's milliseconds and the slowest later one's. The
/// last frame waits for the worker to cover its window so rings can be compared.
fn play_from(visual: &VisualSong, visible: &mut VisibleNotes, instances: &mut Arc<gpu::InstanceRing>,
             from: u64, frames: usize, speed: f32) -> (f64, f64) {
    let future_us = (speed * 1e6) as u64;
    let (mut first, mut worst) = (0.0, 0.0f64);
    let start = Instant::now();
    for f in 0..frames {
        let now = from + f as u64 * 1_000_000 / 60;
        let end = now + future_us;
        let t = Instant::now();
        visible.advance(&visual.data, now, end, future_us / 900);
        if f + 1 == frames {
            for _ in 0..5000 {
                if visible.through >= end { break; }
                std::thread::sleep(Duration::from_millis(1));
                visible.advance(&visual.data, now, end, future_us / 900);
            }
        }
        crate::build_note_instances(visual, visible, now, end, speed, 900, true, crate::Perspective::OFF, instances);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        if f == 0 {
            first = ms;
            let a = visible.timing;
            eprintln!("  first frame: decode {:.0} ms (scanned {} records, {} notes), retain {:.0}, sort {:.0}, cull/index {:.0}, build {:.0}",
                a.decode.as_secs_f64() * 1e3, visible.last_scanned, visible.last_batch, a.retain.as_secs_f64() * 1e3,
                a.sort.as_secs_f64() * 1e3, a.cull.as_secs_f64() * 1e3, (ms - (a.decode + a.cull).as_secs_f64() * 1e3).max(0.0));
        } else if f + 1 < frames {
            worst = worst.max(ms); // the last frame waits for the worker, so it is not timed
            if ms > 500.0 {
                let a = visible.timing;
                eprintln!("  slow frame {f}: {ms:.0} ms = decode {:.0} + retain {:.0} + sort {:.0} + cull/index {:.0}; {} notes in, window {} live, through {:.2} s, now {:.2} s",
                    a.decode.as_secs_f64() * 1e3, a.retain.as_secs_f64() * 1e3, a.sort.as_secs_f64() * 1e3, a.cull.as_secs_f64() * 1e3,
                    visible.last_batch, visible.window.live, visible.through as f64 / 1e6, now as f64 / 1e6);
            }
        }
        if let Some(wait) = Duration::from_micros((f as u64 + 1) * 1_000_000 / 60).checked_sub(start.elapsed()) { std::thread::sleep(wait); }
    }
    (first, worst)
}
