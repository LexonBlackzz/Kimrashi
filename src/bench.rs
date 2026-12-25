//! Headless playback for synth testing: play a range of a MIDI file through the
//! synth with no window, printing player and synth numbers each second and writing
//! the stats CSVs (plus SVMS's per-callback CSV when the synth is SVMS).
//!
//! `kimrashi --engine <file>` times the playback engine alone over the whole file.
//!
//! `kimrashi --play <file> [--from m:ss] [--to m:ss] [--dll <KDMAPI dll>]
//!  [--batch] [--longdata] [--no-skip] [--limit <notes/s>] [--speed <x>]
//!  [--loop-for <seconds>] [--json] [--parent-pid <pid>]`
//!
//! Exit codes: 0 done, 1 other error, 2 bad arguments, 3 the KDMAPI dll did not
//! load, 4 the MIDI did not load, 5 the player stopped responding.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::unbounded;

use crate::clock::PlaybackClock;
use crate::omnimidi::OmniMIDI;
use crate::output::OutputChoice;
use crate::player::{Player, PlayerCommand};
use crate::song::SongData;

struct Args {
    file: String,
    from_us: u64,
    to_us: Option<u64>,
    dll: Option<String>,
    batch: bool,
    long_data: bool,
    skip: bool,
    limit: u32,
    speed: f64,
    /// Print what the range contains instead of playing it.
    analyze: bool,
    /// Wall seconds to keep playing: the range restarts from `--from` until then.
    loop_for_s: Option<f64>,
    /// One JSON object per playback second on stdout instead of the table.
    json: bool,
    /// Exit when this process exits (a test harness that started us).
    parent_pid: Option<u32>,
}

/// Why headless playback stopped, as the process exit code.
pub struct Failure(pub i32, pub String);

const EXIT_ARGS: i32 = 2;
const EXIT_DLL: i32 = 3;
const EXIT_MIDI: i32 = 4;
const EXIT_STALLED: i32 = 5;

pub fn parse_time(s: &str) -> Result<u64, String> {
    let secs = match s.split_once(':') {
        Some((m, s)) => m.parse::<f64>().map_err(|e| e.to_string())? * 60.0 + s.parse::<f64>().map_err(|e| e.to_string())?,
        None => s.parse::<f64>().map_err(|e| e.to_string())?,
    };
    Ok((secs * 1e6) as u64)
}

fn parse(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args { file: String::new(), from_us: 0, to_us: None, dll: None, batch: false, long_data: false, skip: true, limit: 0, speed: 1.0, analyze: false, loop_for_s: None, json: false, parent_pid: None };
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--play" => a.file = val()?,
            "--from" => a.from_us = parse_time(&val()?)?,
            "--to" => a.to_us = Some(parse_time(&val()?)?),
            "--dll" => a.dll = Some(val()?),
            "--batch" => a.batch = true,
            "--longdata" => a.long_data = true,
            "--analyze" => a.analyze = true,
            "--no-skip" => a.skip = false,
            "--limit" => a.limit = val()?.parse().map_err(|e| format!("--limit: {e}"))?,
            "--speed" => a.speed = val()?.parse().map_err(|e| format!("--speed: {e}"))?,
            "--loop-for" => {
                let s: f64 = val()?.parse().map_err(|e| format!("--loop-for: {e}"))?;
                // At most ~31 years: more (or inf) overflows `Duration` / `Instant`.
                if !(s > 0.0 && s <= 1e9) {
                    return Err("--loop-for needs a positive number of seconds, at most 1e9".into());
                }
                a.loop_for_s = Some(s);
            }
            "--json" => a.json = true,
            "--parent-pid" => a.parent_pid = Some(val()?.parse().map_err(|e| format!("--parent-pid: {e}"))?),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if a.file.is_empty() { Err("--play <file> is required".into()) } else { Ok(a) }
}

/// Run if the command line asks for headless playback; returns false otherwise.
pub fn run_from_args() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--engine") {
        // The playback engine alone (no synth, no clock) over a whole file.
        let song = std::sync::Arc::new(SongData::load(&args[i + 1], 127, &crate::parser::Progress::default()).expect("load"));
        let m = &song.midi;
        let refs: usize = m.tracks.iter().map(|t| t.len()).sum();
        println!("packed: {} tracks, {} chunk refs, {} distinct chunks, {} MB stored of {} MB before dedup",
            m.tracks.len(), refs, m.chunks.len(), m.store.len() >> 20, m.logical_bytes >> 20);
        let (decoded, played, hash, secs) = crate::player::bench_engine(&song);
        println!("engine: {secs:.2} s, {} distinct notes ({}/s), {} counting repeated tracks ({}/s)",
            crate::si(decoded as f64), crate::si(decoded as f64 / secs), crate::si(played as f64), crate::si(played as f64 / secs));
        println!("hash {hash:016x}");
        return true;
    }
    if !args.iter().any(|a| a == "--play" || a == "--analyze") {
        return false;
    }
    if let Err(e) = parse(args.into_iter()).map_err(|e| Failure(EXIT_ARGS, e)).and_then(run) {
        eprintln!("error: {}", e.1);
        std::process::exit(e.0);
    }
    true
}

/// Per second of the range: note-ons, key range, note lengths, channels in use,
/// and the non-note events by kind.
fn analyze(a: &Args) -> Result<(), String> {
    use crate::parser::{Record, TrackReader};
    let song = SongData::load(&a.file, 127, &crate::parser::Progress::default()).map_err(|e| e.to_string())?;
    let tempo = &song.tempo;
    let end_us = a.to_us.unwrap_or(tempo.duration_us());
    let (t0, t1) = (tempo.time_to_tick(a.from_us), tempo.time_to_tick(end_us));
    let secs = ((end_us - a.from_us) / 1_000_000 + 1) as usize;
    #[derive(Default, Clone)]
    struct Sec { ons: u64, keys: Vec<u64>, len_us: f64, chans: u16, other: std::collections::BTreeMap<String, u64> }
    let mut per = vec![Sec { keys: vec![0; crate::KEYS], ..Default::default() }; secs];
    for i in 0..song.midi.tracks.len() {
        let t = song.midi.track(i);
        let mut r = TrackReader::default();
        let (mut cache, mut at_end) = (Default::default(), Default::default());
        while let Some((tick, rec)) = r.next(t) {
            if tick >= t1 { break; }
            if tick < t0 { continue; }
            let us = tempo.tick_to_time_with_cache(tick, &mut cache);
            let s = &mut per[(us.saturating_sub(a.from_us) / 1_000_000) as usize];
            match rec {
                Record::Note { ch, key, dur, .. } => {
                    s.ons += 1;
                    s.keys[key as usize] += 1;
                    s.chans |= 1 << ch;
                    if let Some(d) = dur {
                        s.len_us += (tempo.tick_to_time_with_cache(tick + d as u64, &mut at_end) - us) as f64;
                    }
                }
                Record::Sysex { .. } => *s.other.entry("sysex".into()).or_default() += 1,
                Record::Other { status, d1, .. } => {
                    let kind = match status & 0xF0 {
                        0xB0 => format!("cc{d1}"),
                        0xC0 => format!("prog{d1}"),
                        0xE0 => "bend".into(),
                        0xD0 => "chanpress".into(),
                        0xA0 => "polypress".into(),
                        _ => format!("{status:02x}"),
                    };
                    *s.other.entry(kind).or_default() += 1;
                }
            }
        }
    }
    for (i, s) in per.iter().enumerate() {
        let lo = s.keys.iter().position(|&n| n > 0).unwrap_or(0);
        let hi = s.keys.iter().rposition(|&n| n > 0).unwrap_or(0);
        let mean = s.keys.iter().enumerate().map(|(k, &n)| k as u64 * n).sum::<u64>() as f64 / s.ons.max(1) as f64;
        let other: Vec<String> = s.other.iter().map(|(k, n)| format!("{k}:{}", crate::si(*n as f64))).collect();
        println!(
            "{} ons {:>7} keys {lo:>3}-{hi:<3} mean {mean:5.1} avg len {:7.1} ms chans {:016b} {}",
            crate::format_timestamp(a.from_us + i as u64 * 1_000_000),
            crate::si(s.ons as f64),
            s.len_us / s.ons.max(1) as f64 / 1e3,
            s.chans,
            other.join(" "),
        );
    }
    Ok(())
}

fn run(a: Args) -> Result<(), Failure> {
    if a.analyze {
        return analyze(&a).map_err(|e| Failure(EXIT_MIDI, e));
    }
    if let Some(pid) = a.parent_pid {
        exit_with_parent(pid);
    }
    let omni = unsafe { OmniMIDI::load(a.dll.as_deref()) }.map_err(|e| Failure(EXIT_DLL, format!("loading the KDMAPI dll: {e}")))?;
    if !unsafe { omni.available() } {
        return Err(Failure(EXIT_DLL, "KDMAPI not available".into()));
    }
    let omni = Arc::new(omni);
    let progress = crate::parser::Progress::default();
    let song = SongData::load(&a.file, 127, &progress).map_err(|e| Failure(EXIT_MIDI, e.to_string()))?;
    let end_us = a.to_us.unwrap_or(song.tempo.duration_us()).min(song.tempo.duration_us());
    eprintln!("loaded {} in {:.2} s; playing {:.1}..{:.1} s", a.file, song.load_time.as_secs_f64(), a.from_us as f64 / 1e6, end_us as f64 / 1e6);

    let (cmd_tx, cmd_rx) = unbounded();
    let (tel_tx, tel_rx) = crate::player::latest();
    let stop = Arc::new(AtomicBool::new(false));
    let clock = Arc::new(PlaybackClock::new());
    clock.set_speed(a.speed);
    Player::new(Some(omni), OutputChoice::Kdmapi, cmd_rx, tel_tx, stop.clone(), clock.clone());
    for cmd in [
        PlayerCommand::SetSkipping(a.skip),
        PlayerCommand::SetSynthLimit(a.limit),
        PlayerCommand::SetSvmsBatch(a.batch),
        PlayerCommand::SetLongData(a.long_data),
        PlayerCommand::SetStatsLog(true),
        PlayerCommand::Play(song.clone()),
        PlayerCommand::Seek(a.from_us),
    ] {
        let _ = cmd_tx.send(cmd);
    }

    if !a.json {
        println!(
            "{:>7} {:>6} {:>6} {:>7} {:>7} {:>6} | {:>5} {:>5} {:>7} {:>7} {:>6} {:>7} {:>9} {:>6} {:>4}",
            "song", "NPS", "skip", "msg/s", "ns/msg", "lag", "load", "max", "events", "late", "skipms", "voices", "backlog", "block", "path"
        );
    }
    let started = Instant::now();
    let deadline = a.loop_for_s.map(|s| started + Duration::from_secs_f64(s));
    let mut last_second = u64::MAX;
    let mut rewinding = false;
    let mut log_path = None;
    loop {
        let Ok(t) = tel_rx.recv_timeout(Duration::from_secs(10)) else {
            return Err(Failure(EXIT_STALLED, "player stopped responding".into()));
        };
        log_path = t.log_path.clone().or(log_path);
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        if t.playback_time_us < a.from_us {
            continue;
        }
        let second = t.playback_time_us / 1_000_000;
        if second != last_second {
            last_second = second;
            let s = t.svms.clone().unwrap_or_default();
            if a.json {
                println!(
                    "{{\"t\":{:.3},\"nps\":{},\"skipped_nps\":{},\"lag_ms\":{:.3},\"load\":{:.2},\"voices\":{},\"late_per_s\":{}}}",
                    t.playback_time_us as f64 / 1e6,
                    t.nps,
                    t.skipped_nps,
                    t.lag_us as f64 / 1e3,
                    s.load_avg,
                    s.active_voices,
                    s.late_per_s as u64,
                );
            } else {
                println!(
                    "{:>7} {:>6} {:>6} {:>7} {:>7.0} {:>6.1} | {:>4.0}% {:>4.0}% {:>7} {:>7} {:>6.0} {:>7} {:>9} {:>6.1} {:>4}",
                    crate::format_timestamp(t.playback_time_us),
                    crate::si(t.nps as f64),
                    crate::si(t.skipped_nps as f64),
                    crate::si(t.stats.msgs_per_sec as f64),
                    t.stats.synth_ns_per_msg,
                    t.lag_us as f64 / 1e3,
                    s.load_avg,
                    s.load_max,
                    crate::si(s.events_per_s),
                    crate::si(s.late_per_s),
                    s.skipped_ms,
                    crate::si(s.active_voices as f64),
                    crate::si((s.scheduled_backlog + s.ingress_backlog + s.compiled_backlog) as f64),
                    s.blocked_ms_per_s,
                    crate::svms::paths(s.paths),
                );
            }
        }
        if rewinding {
            // Telemetry from before the seek may still show the end of the range.
            rewinding = t.playback_time_us >= end_us || !t.is_playing;
            continue;
        }
        if t.playback_time_us >= end_us || (!t.is_playing && t.playback_time_us > a.from_us) {
            if deadline.is_none() {
                break;
            }
            // Looping: back to the start of the range (a finished song is paused, so resume too).
            let _ = cmd_tx.send(PlayerCommand::Seek(a.from_us));
            let _ = cmd_tx.send(PlayerCommand::Resume);
            last_second = u64::MAX;
            rewinding = true;
        }
    }
    let _ = cmd_tx.send(PlayerCommand::Stop);
    std::thread::sleep(Duration::from_millis(300)); // let the output close (and its logs flush)
    if a.json {
        println!("{{\"done\":true,\"elapsed_s\":{:.3}}}", started.elapsed().as_secs_f64());
    }
    if let Some(p) = log_path {
        eprintln!("stats: {p}\nsvms:  {}", p.replace(".csv", "_svms.csv"));
    }
    Ok(())
}

/// Exit (code 0) as soon as the process `pid` has exited, so a harness that dies
/// does not leave us playing.
fn exit_with_parent(pid: u32) {
    #[cfg(windows)]
    unsafe {
        use winapi::um::processthreadsapi::OpenProcess;
        use winapi::um::synchapi::WaitForSingleObject;
        use winapi::um::winbase::INFINITE;
        use winapi::um::winnt::SYNCHRONIZE;
        let handle = OpenProcess(SYNCHRONIZE, 0, pid) as usize;
        if handle == 0 {
            let e = std::io::Error::last_os_error();
            // ERROR_INVALID_PARAMETER: no such process. Anything else (access denied) says
            // nothing about whether it runs, so play on without watching it.
            if e.raw_os_error() == Some(87) {
                eprintln!("parent {pid} is already gone");
                std::process::exit(0);
            }
            eprintln!("cannot watch parent {pid} ({e}); playing on");
            return;
        }
        std::thread::spawn(move || {
            WaitForSingleObject(handle as winapi::um::winnt::HANDLE, INFINITE);
            std::process::exit(0);
        });
    }
    #[cfg(not(windows))]
    let _ = pid;
}


#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parse_loop_json_parent() {
        let a = args(&["--play", "a.mid", "--loop-for", "12", "--json", "--parent-pid", "42"]).unwrap();
        assert_eq!(a.loop_for_s, Some(12.0));
        assert!(a.json);
        assert_eq!(a.parent_pid, Some(42));
    }

    #[test]
    fn parse_rejects_bad_loop() {
        assert!(args(&["--play", "a.mid", "--loop-for", "x"]).is_err());
        assert!(args(&["--play", "a.mid", "--loop-for", "0"]).is_err());
        assert!(args(&["--play", "a.mid", "--loop-for", "inf"]).is_err());
        assert!(args(&["--play", "a.mid", "--loop-for", "NaN"]).is_err());
        assert!(args(&["--play", "a.mid", "--loop-for", "1e300"]).is_err());
    }

    #[test]
    fn parse_defaults_keep_old_behaviour() {
        let a = args(&["--play", "a.mid"]).unwrap();
        assert_eq!(a.loop_for_s, None);
        assert!(!a.json);
        assert_eq!(a.parent_pid, None);
    }
}
