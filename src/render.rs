//! Audio render: `kimrashi --render <midi> <out.wav> --soundfont <sf2> [--dll <SVMSAPI.dll>]`
//! `[--from m:ss] [--to m:ss] [--rate 48000] [--voices n] [--block frames] [--threads n]`
//! `[--tail s] [--gpu n] [--volume x] [--v3] [--performance] [--limiter]`
//! Plays the song into an SVMS offline session block by block, with no clock: a slow stretch
//! just takes longer, a quick one finishes sooner, and nothing is ever late. The result is a
//! stereo 32-bit float WAV. Needs SVMSAPI.dll with offline sessions; the v4 core is used unless
//! `--v3` is given. The render is exact (Quality mode) unless `--performance` takes the SVMS
//! config's shortcuts. Events land on their exact sample frame; SysEx is not rendered.

use std::{ffi::{c_char, CString}, io::{Seek, SeekFrom, Write}, time::Instant};

use crate::{bench::parse_time, player::walk_song, song::SongData};

const RESULT_OK: i32 = 0;
const SESSION_OFFLINE_RENDER: u32 = 1;
const FLAG_V4_CORE: u32 = 1;
const STRUCT_VERSION_1: u32 = 1;

type Session = u64;

#[repr(C)]
#[derive(Clone, Copy)]
struct OfflineEvent {
    frame_offset: u32,
    packed_message: u32,
    reserved: [u32; 2],
}

/// `SVMS_OfflineSessionConfig` (80 bytes).
#[repr(C)]
#[derive(Default)]
struct SessionConfig {
    struct_size: u32,
    struct_version: u32,
    session_kind: u32,
    flags: u32,
    sample_rate: u32,
    max_voices: u32,
    render_threads: u32,
    max_block_frames: u32,
    render_backend: u32,
    limiter_enabled: u32,
    limiter_algorithm: u32,
    master_volume: f32,
    limiter_threshold: f32,
    limiter_lookahead_ms: f32,
    limiter_attack_ms: f32,
    limiter_release_ms: f32,
    shards: u32,
    gpu_api: u32,
    reserved: [u32; 2],
}

type GetInterfaceFn = unsafe extern "C" fn(u32, u32, *mut Interface) -> i32;

/// `SVMS_Interface` up to `get_offline_telemetry`; the entries before it are placeholders.
#[repr(C)]
struct Interface {
    struct_size: u32,
    struct_version: u32,
    abi_version: u32,
    reserved0: u32,
    capabilities: u64,
    product: [u32; 4],
    _create_session: usize,
    destroy_session: Option<unsafe extern "C" fn(Session) -> i32>,
    _send: [usize; 14],            // send_short .. panic
    create_offline_session: Option<unsafe extern "C" fn(*const SessionConfig, *const c_char, *mut Session) -> i32>,
    render_offline: Option<unsafe extern "C" fn(Session, *const OfflineEvent, u32, *mut f32, *mut f32, u32) -> i32>,
    get_offline_telemetry: Option<unsafe extern "C" fn(Session, *mut u64) -> i32>,
}

struct Args {
    midi: String,
    out: String,
    soundfont: String,
    dll: String,
    from_us: u64,
    to_us: Option<u64>,
    rate: u32,
    voices: u32,
    block: u32,
    threads: u32,
    tail_s: f64,
    gpu: u32,
    volume: f32,
    v3: bool,
    performance: bool,
    limiter: bool,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        midi: String::new(), out: String::new(), soundfont: String::new(), dll: if cfg!(windows) { "SVMSAPI.dll" } else { "./libsvmsapi.so" }.into(),
        from_us: 0, to_us: None, rate: 48000, voices: 1_000_000, block: 4096, threads: 0, tail_s: 6.0, gpu: 0, volume: 1.0, v3: false, performance: false, limiter: false,
    };
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        let mut val = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        fn num<T: std::str::FromStr>(name: &str, s: String) -> Result<T, String> {
            s.parse().map_err(|_| format!("{name}: not a number: {s}"))
        }
        match arg.as_str() {
            "--render" => {}
            "--soundfont" => a.soundfont = val()?,
            "--dll" => a.dll = val()?,
            "--from" => a.from_us = parse_time(&val()?)?,
            "--to" => a.to_us = Some(parse_time(&val()?)?),
            "--rate" => a.rate = num("--rate", val()?)?,
            "--voices" => a.voices = num("--voices", val()?)?,
            "--block" => a.block = num("--block", val()?)?,
            "--threads" => a.threads = num("--threads", val()?)?,
            "--tail" => a.tail_s = num("--tail", val()?)?,
            "--gpu" => a.gpu = num("--gpu", val()?)?,
            "--volume" => a.volume = num("--volume", val()?)?,
            "--v3" => a.v3 = true,
            "--performance" => a.performance = true,
            "--limiter" => a.limiter = true,
            _ if !arg.starts_with("--") => positional.push(arg),
            _ => return Err(format!("unknown option {arg}")),
        }
    }
    let [midi, out] = <[String; 2]>::try_from(positional).map_err(|_| "--render needs <midi> <out.wav>".to_string())?;
    (a.midi, a.out) = (midi, out);
    if a.soundfont.is_empty() {
        return Err("--soundfont <sf2> is required".into());
    }
    if !(8000..=384_000).contains(&a.rate) || !(16..=1_048_576).contains(&a.block) || a.voices == 0 {
        return Err("--rate 8000..384000, --block 16..1048576, --voices at least 1".into());
    }
    Ok(a)
}

/// A float WAV written as it goes; the sizes are filled in at the end.
struct Wav {
    file: std::io::BufWriter<std::fs::File>,
    frames: u64,
}

impl Wav {
    fn create(path: &str, rate: u32) -> std::io::Result<Self> {
        let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
        file.write_all(b"RIFF\0\0\0\0WAVEfmt ")?;
        file.write_all(&16u32.to_le_bytes())?;
        file.write_all(&3u16.to_le_bytes())?; // IEEE float
        file.write_all(&2u16.to_le_bytes())?;
        file.write_all(&rate.to_le_bytes())?;
        file.write_all(&(rate * 8).to_le_bytes())?;
        file.write_all(&8u16.to_le_bytes())?;
        file.write_all(&32u16.to_le_bytes())?;
        file.write_all(b"data\0\0\0\0")?;
        Ok(Self { file, frames: 0 })
    }

    fn write(&mut self, left: &[f32], right: &[f32]) -> std::io::Result<()> {
        let mut bytes = Vec::with_capacity(left.len() * 8);
        for (l, r) in left.iter().zip(right) {
            bytes.extend_from_slice(&l.to_le_bytes());
            bytes.extend_from_slice(&r.to_le_bytes());
        }
        self.frames += left.len() as u64;
        self.file.write_all(&bytes)
    }

    fn finish(mut self) -> std::io::Result<()> {
        let data = self.frames * 8;
        if data + 36 > u32::MAX as u64 {
            return Err(std::io::Error::other("the WAV passed 4 GB"));
        }
        self.file.flush()?;
        let file = self.file.get_mut();
        file.seek(SeekFrom::Start(4))?;
        file.write_all(&((data + 36) as u32).to_le_bytes())?;
        file.seek(SeekFrom::Start(40))?;
        file.write_all(&(data as u32).to_le_bytes())
    }
}

/// The offline session and the block being filled.
struct Renderer {
    api: Interface,
    session: Session,
    block: u32,
    /// Song frame of the block being filled.
    start: u64,
    events: Vec<OfflineEvent>,
    left: Vec<f32>,
    right: Vec<f32>,
    wav: Wav,
    peak: f32,
    /// Frames since the last sample above the silence floor.
    quiet_frames: u64,
    failed: Option<String>,
}

impl Renderer {
    /// Renders the block that is being filled and starts the next one.
    fn flush(&mut self) {
        if self.failed.is_some() {
            return;
        }
        let render = self.api.render_offline.expect("checked at open");
        let r = unsafe { render(self.session, self.events.as_ptr(), self.events.len() as u32, self.left.as_mut_ptr(), self.right.as_mut_ptr(), self.block) };
        if r != RESULT_OK {
            self.failed = Some(format!("render_offline failed ({r})"));
            return;
        }
        let peak = self.left.iter().chain(&self.right).fold(0.0f32, |p, v| p.max(v.abs()));
        self.peak = self.peak.max(peak);
        self.quiet_frames = if peak > 1e-5 { 0 } else { self.quiet_frames + self.block as u64 };
        if let Err(e) = self.wav.write(&self.left, &self.right) {
            self.failed = Some(format!("writing the WAV: {e}"));
        }
        self.events.clear();
        self.start += self.block as u64;
    }

    /// Queue `msgs` for song frame `frame`, rendering whole blocks until it falls in the open one.
    fn feed(&mut self, frame: u64, msgs: &[u32]) {
        while frame >= self.start + self.block as u64 && self.failed.is_none() {
            self.flush();
        }
        let offset = frame.saturating_sub(self.start).min(self.block as u64 - 1) as u32;
        self.events.extend(msgs.iter().map(|&m| OfflineEvent { frame_offset: offset, packed_message: m, reserved: [0; 2] }));
    }

    fn voices(&self) -> u32 {
        let mut t = [0u64; 8];
        t[0] = 64 | (STRUCT_VERSION_1 as u64) << 32; // struct_size, struct_version
        match self.api.get_offline_telemetry {
            Some(f) if unsafe { f(self.session, t.as_mut_ptr()) } == RESULT_OK => t[4] as u32, // active_voices at byte 32
            _ => 0,
        }
    }
}

pub fn run_from_args() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.iter().any(|a| a == "--render") {
        return false;
    }
    if let Err(e) = parse(args.into_iter()).and_then(run) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
    true
}

fn run(a: Args) -> Result<(), String> {
    // The SVMS config decides Quality or Performance; a render is exact unless asked otherwise.
    if !a.performance && std::env::var_os("SVMS_CORRECTNESS_MODE").is_none() {
        std::env::set_var("SVMS_CORRECTNESS_MODE", "1");
    }
    let lib = unsafe { libloading::Library::new(&a.dll) }.map_err(|e| format!("loading {}: {e}", a.dll))?;
    let get: GetInterfaceFn = *unsafe { lib.get::<GetInterfaceFn>(b"SVMS_GetInterface\0") }.map_err(|e| format!("{} has no SVMS_GetInterface: {e}", a.dll))?;
    let mut api: Interface = unsafe { std::mem::zeroed() };
    if unsafe { get(1, std::mem::size_of::<Interface>() as u32, &mut api) } != RESULT_OK {
        return Err("SVMS_GetInterface refused the request".into());
    }
    if api.create_offline_session.is_none() || api.render_offline.is_none() {
        return Err("this SVMSAPI.dll has no offline sessions".into());
    }

    let progress = crate::parser::Progress::default();
    let song = SongData::load(&a.midi, 127, &progress).map_err(|e| format!("{}: {e}", a.midi))?;
    let end_us = a.to_us.unwrap_or(song.tempo.duration_us()).min(song.tempo.duration_us());
    if a.from_us >= end_us {
        return Err("--from is past the end".into());
    }
    eprintln!("loaded {} in {:.2} s; rendering {} .. {}", a.midi, song.load_time.as_secs_f64(),
        crate::format_timestamp(a.from_us), crate::format_timestamp(end_us));

    let config = SessionConfig {
        struct_size: std::mem::size_of::<SessionConfig>() as u32,
        struct_version: STRUCT_VERSION_1,
        session_kind: SESSION_OFFLINE_RENDER,
        flags: if a.v3 { 0 } else { FLAG_V4_CORE },
        sample_rate: a.rate,
        max_voices: a.voices,
        render_threads: a.threads,
        max_block_frames: a.block,
        master_volume: a.volume,
        limiter_enabled: a.limiter as u32,
        limiter_algorithm: 1, // adaptive
        limiter_threshold: 1.0,
        limiter_lookahead_ms: 3.0,
        limiter_attack_ms: 0.5,
        limiter_release_ms: 100.0,
        gpu_api: a.gpu,
        ..Default::default()
    };
    let sf = CString::new(a.soundfont.as_str()).map_err(|_| "bad --soundfont path")?;
    let mut session = 0;
    let r = unsafe { (api.create_offline_session.unwrap())(&config, sf.as_ptr(), &mut session) };
    if r != RESULT_OK {
        return Err(format!("could not create the offline session ({r}): check the SoundFont path, and that this SVMSAPI.dll has the v4 core (or pass --v3)"));
    }
    let wav = Wav::create(&a.out, a.rate).map_err(|e| format!("{}: {e}", a.out))?;
    let mut r = Renderer {
        api, session, block: a.block, start: 0, events: Vec::new(),
        left: vec![0.0; a.block as usize], right: vec![0.0; a.block as usize],
        wav, peak: 0.0, quiet_frames: 0, failed: None,
    };

    let started = Instant::now();
    let rate = a.rate as u128;
    let mut next_report = 0u64;
    let left_out = walk_song(&song, a.from_us, end_us, |us, msgs| {
        let frame = (us.saturating_sub(a.from_us) as u128 * rate / 1_000_000) as u64;
        r.feed(frame, msgs);
        if us >= next_report {
            next_report = us + 1_000_000;
            let done = us.saturating_sub(a.from_us) as f64 / 1e6;
            eprintln!("{:>7}  {:5.2}x realtime  {} voices", crate::format_timestamp(us), done / started.elapsed().as_secs_f64().max(1e-9), crate::si(r.voices() as f64));
        }
    });

    // Let the last notes ring out: `--tail` seconds at most, less once a second of silence has passed.
    let tail_frames = (a.tail_s * a.rate as f64) as u64;
    let song_frames = ((end_us - a.from_us) as u128 * rate / 1_000_000) as u64;
    while r.failed.is_none() && r.start < song_frames {
        r.flush();
    }
    let tail_start = r.start;
    while r.failed.is_none() && r.start < tail_start + tail_frames && r.quiet_frames < a.rate as u64 {
        r.flush();
    }
    if let Some(e) = r.failed.take() {
        return Err(e);
    }
    let (frames, peak) = (r.wav.frames, r.peak);
    r.wav.finish().map_err(|e| format!("{}: {e}", a.out))?;
    if let Some(destroy) = r.api.destroy_session {
        unsafe { destroy(session) };
    }
    eprintln!("wrote {} ({:.1} s of audio in {:.1} s, peak {:.3}){}", a.out, frames as f64 / a.rate as f64, started.elapsed().as_secs_f64(), peak,
        if left_out > 0 { format!("; {left_out} SysEx messages left out") } else { String::new() });
    if peak > 1.0 {
        eprintln!("note: the peak is over 1.0; the file is float, so nothing is clipped (lower --volume or normalise it)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn needs_files_and_a_soundfont() {
        assert!(args(&["--render", "a.mid", "b.wav"]).is_err());
        assert!(args(&["--render", "a.mid", "--soundfont", "x.sf2"]).is_err());
        let a = args(&["--render", "a.mid", "b.wav", "--soundfont", "x.sf2", "--rate", "44100", "--from", "1:00"]).unwrap();
        assert_eq!((a.rate, a.from_us, a.v3), (44100, 60_000_000, false));
        assert!(args(&["--render", "a.mid", "b.wav", "--soundfont", "x.sf2", "--rate", "5"]).is_err());
    }

    #[test]
    fn wav_header_gets_its_sizes() {
        let path = std::env::temp_dir().join(format!("kim_render_{}.wav", std::process::id()));
        let mut w = Wav::create(path.to_str().unwrap(), 48000).unwrap();
        w.write(&[0.5, -0.5], &[0.25, 0.0]).unwrap();
        w.finish().unwrap();
        let b = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(b.len(), 44 + 16);
        assert_eq!(u32::from_le_bytes(b[4..8].try_into().unwrap()), 36 + 16);
        assert_eq!(u32::from_le_bytes(b[40..44].try_into().unwrap()), 16);
        assert_eq!(f32::from_le_bytes(b[44..48].try_into().unwrap()), 0.5);
        assert_eq!(f32::from_le_bytes(b[48..52].try_into().unwrap()), 0.25);
    }
}
