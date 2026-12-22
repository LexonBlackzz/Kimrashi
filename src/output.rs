//! MIDI output: OmniMIDI's KDMAPI, or any Windows MIDI (WinMM) device such as the
//! Microsoft GS Wavetable Synth.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use winapi::um::mmeapi::{
    midiOutClose, midiOutGetDevCapsW, midiOutGetNumDevs, midiOutLongMsg, midiOutOpen,
    midiOutPrepareHeader, midiOutReset, midiOutShortMsg, midiOutUnprepareHeader,
};
use winapi::um::mmsystem::{CALLBACK_NULL, HMIDIOUT, MIDIHDR, MIDIOUTCAPSW};

const MHDR_DONE: u32 = 1;

use crate::clock::PlaybackClock;
use crate::omnimidi::OmniMIDI;
use crate::svms;

/// Tests: what a closed output pretends each message costs the synth (ns).
#[cfg(test)]
pub static SIM_SYNTH_NS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Tests: what a closed output was sent, while this is `Some`.
#[cfg(test)]
pub static CAPTURE: Mutex<Option<Vec<u32>>> = Mutex::new(None);

/// Tests: while this is `Some`, a closed output takes timestamps (ns, see `test_ns`), and this
/// is what it was sent: messages and their times, as of now for those sent without one.
#[cfg(test)]
pub static CAPTURE_TIMED: Mutex<Option<Vec<(u32, u64)>>> = Mutex::new(None);

#[cfg(test)]
fn test_ns() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
}

#[derive(Clone, Debug, PartialEq)]
pub enum OutputChoice {
    Kdmapi,
    /// WinMM device id.
    WinMM(u32),
}

/// Available outputs with display names. KDMAPI is listed first when OmniMIDI is available.
pub fn list_outputs(kdmapi_available: bool) -> Vec<(OutputChoice, String)> {
    let mut outputs = Vec::new();
    if kdmapi_available {
        outputs.push((OutputChoice::Kdmapi, "KDMAPI (OmniMIDI.dll)".to_owned()));
    }
    for id in 0..unsafe { midiOutGetNumDevs() } {
        let mut caps: MIDIOUTCAPSW = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<MIDIOUTCAPSW>() as u32;
        if unsafe { midiOutGetDevCapsW(id as usize, &mut caps, size) } == 0 {
            let name = caps.szPname;
            let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            outputs.push((OutputChoice::WinMM(id), String::from_utf16_lossy(&name[..len])));
        }
    }
    outputs
}

/// What an SVMS output needs from the player: the clock (to place callbacks in
/// the song), where to log callbacks, and whether to submit through SVMS's batch API.
pub struct SvmsSetup {
    pub clock: Arc<PlaybackClock>,
    pub log: Arc<Mutex<Option<PathBuf>>>,
    pub batch: bool,
    /// Use SVMS's direct page feed when it has one.
    pub direct: bool,
}

/// The SVMS side of a KDMAPI output, when the DLL is SVMS.
pub struct Svms {
    link: Arc<svms::Link>,
    monitor: Option<svms::Monitor>,
    batch: Cell<bool>,
    scratch: RefCell<Vec<svms::ShortEvent>>,
}

/// Set while a song with keys above 127 (a 256-key file) plays on a synth that cannot take them:
/// those notes are left out (see `Output::prepare_song`).
static DROP_WIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A note-on or note-off whose key has the eighth bit set.
#[inline(always)]
fn is_wide_note(msg: u32) -> bool {
    msg & 0xE0 == 0x80 && msg & 0x8000 != 0
}

/// Messages per call with timestamps, at most: their events (16 bytes each) then stay in the
/// CPU's cache from here to the synth, where the 100 M messages of one dense tick took more
/// than a gigabyte. SVMS looks for copies of a note in stretches of this many.
pub const PIECE: usize = 1 << 15;

/// Hand `msgs` to `send` as events, in order and in pieces of up to `PIECE`; `stamps` as in
/// `Output::send_batch_at`, `events` is scratch.
fn in_pieces(msgs: &[u32], stamps: &[(u64, u32)], events: &mut Vec<svms::ShortEvent>, mut send: impl FnMut(&[svms::ShortEvent])) {
    events.clear();
    let mut at = 0;
    for &(stamp, end) in stamps {
        while at < end as usize {
            let to = (end as usize).min(at + PIECE - events.len());
            events.extend(msgs[at..to].iter().map(|&m| svms::short_event_at(m, stamp)));
            at = to;
            if events.len() == PIECE {
                send(events);
                events.clear();
            }
        }
    }
    if !events.is_empty() {
        send(events);
    }
}

/// An open output. Closes itself on drop.
pub enum Output {
    Closed,
    Kdmapi(Arc<OmniMIDI>, Option<Svms>),
    WinMM(HMIDIOUT),
}

impl Output {
    pub fn open(choice: &OutputChoice, omni: Option<&Arc<OmniMIDI>>, setup: &SvmsSetup) -> Self {
        match choice {
            OutputChoice::Kdmapi => match omni {
                Some(omni) if unsafe { omni.init_stream() } => {
                    let svms = omni.svms_get_interface.and_then(svms::Link::open).map(|link| {
                        let link = Arc::new(link);
                        link.set_direct(setup.direct);
                        Svms {
                            monitor: svms::Monitor::start(link.clone(), setup.clock.clone(), setup.log.clone()),
                            batch: Cell::new(setup.batch && link.can_batch()),
                            link,
                            scratch: RefCell::new(Vec::new()),
                        }
                    });
                    Output::Kdmapi(omni.clone(), svms)
                }
                _ => {
                    eprintln!("InitializeKDMAPIStream failed.");
                    Output::Closed
                }
            },
            OutputChoice::WinMM(id) => {
                let mut h: HMIDIOUT = std::ptr::null_mut();
                if unsafe { midiOutOpen(&mut h, *id, 0, 0, CALLBACK_NULL) } == 0 {
                    Output::WinMM(h)
                } else {
                    eprintln!("midiOutOpen({id}) failed.");
                    Output::Closed
                }
            }
        }
    }

    /// Whether this synth takes keys 128..=255 as the eighth bit of the key byte: SVMS does (see
    /// its README, "Extended keys"); other synths and WinMM drop or mask that bit.
    pub fn takes_wide_keys(&self) -> bool {
        matches!(self, Output::Kdmapi(omni, _) if omni.svms_get_interface.is_some())
    }

    /// Call when a song starts or the output changes, with the song's highest key. A song within
    /// 0..=127 is never touched; a wider one has its keys above 127 left out where the synth can't play them.
    pub fn prepare_song(&self, highest_key: u8) {
        DROP_WIDE.store(highest_key >= 128 && !self.takes_wide_keys(), std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_open(&self) -> bool {
        !matches!(self, Output::Closed)
    }

    #[inline]
    pub fn send(&self, msg: u32) {
        if DROP_WIDE.load(std::sync::atomic::Ordering::Relaxed) && is_wide_note(msg) {
            return;
        }
        match self {
            Output::Closed => {}
            Output::Kdmapi(omni, _) => unsafe { omni.send_short(msg) },
            Output::WinMM(h) => unsafe {
                midiOutShortMsg(*h, msg);
            },
        }
    }
}

impl Output {
    /// Throw away what the synth has queued and cut its voices, where it can. SVMS is left
    /// to the controllers sent after (its queue is the timed events, which play out first).
    pub fn reset(&self) {
        match self {
            Output::Kdmapi(omni, None) => unsafe { omni.reset_stream() },
            Output::WinMM(h) => unsafe {
                midiOutReset(*h);
            },
            _ => {}
        }
    }

    /// Whether events can be submitted with exact times (SVMS's native API).
    pub fn can_timed(&self) -> bool {
        #[cfg(test)]
        if matches!(self, Output::Closed) {
            return CAPTURE_TIMED.lock().unwrap().is_some();
        }
        matches!(self, Output::Kdmapi(_, Some(s)) if s.link.can_timestamp())
    }

    /// The synth's clock: (ticks now, ticks per second), the domain of event timestamps.
    pub fn synth_clock(&self) -> Option<(u64, u64)> {
        match self {
            Output::Kdmapi(_, Some(s)) if s.link.can_timestamp() => Some(s.link.clock()),
            #[cfg(test)]
            Output::Closed => Some((test_ns(), 1_000_000_000)),
            _ => None,
        }
    }

    /// Submit messages, each to sound at its timestamp (see `synth_clock`): `stamps` holds
    /// runs of messages with the same one, as (timestamp, where in `msgs` the run ends).
    pub fn send_batch_at(&self, msgs: &[u32], stamps: &[(u64, u32)]) {
        #[cfg(test)]
        if let Some(v) = CAPTURE_TIMED.lock().unwrap().as_mut() {
            in_pieces(msgs, stamps, &mut Vec::new(), |events| v.extend(events.iter().map(|e| (e.packed_message, e.timestamp_qpc))));
        }
        if let Output::Kdmapi(_, Some(s)) = self {
            in_pieces(msgs, stamps, &mut s.scratch.borrow_mut(), |events| s.link.send_batch(events));
        }
    }

    /// Whether long messages can carry batches of events: a KDMAPI synth with the long-data
    /// exports, other than SVMS, whose `SendDirectLongData` only takes complete SysEx
    /// (F0 .. F7) and quietly ignores anything else, a byte stream included.
    pub fn can_long(&self) -> bool {
        matches!(self, Output::Kdmapi(omni, _) if omni.has_long() && omni.svms_get_interface.is_none())
    }

    /// Send one SysEx (or other long) message, status byte included.
    pub fn send_long(&self, bytes: &[u8]) {
        match self {
            Output::Closed => {}
            Output::Kdmapi(_, Some(s)) if s.link.can_sysex() && bytes.first() == Some(&0xF0) => s.link.send_sysex(bytes),
            Output::Kdmapi(omni, _) => unsafe { omni.send_long_msg(bytes) },
            Output::WinMM(h) => unsafe {
                // Boxed: a device that never finishes keeps the header (and its copy of
                // the bytes), so then both are leaked instead of freed under it.
                let mut data = bytes.to_vec().into_boxed_slice();
                let mut hdr: Box<MIDIHDR> = Box::new(std::mem::zeroed());
                hdr.lpData = data.as_mut_ptr() as *mut _;
                hdr.dwBufferLength = bytes.len() as u32;
                hdr.dwBytesRecorded = bytes.len() as u32;
                let size = std::mem::size_of::<MIDIHDR>() as u32;
                if midiOutPrepareHeader(*h, &mut *hdr, size) != 0 {
                    return;
                }
                if midiOutLongMsg(*h, &mut *hdr, size) == 0 {
                    // The device reads the buffer until it's done with it.
                    let start = std::time::Instant::now();
                    while std::ptr::addr_of!(hdr.dwFlags).read_unaligned() & MHDR_DONE == 0
                        && start.elapsed() < std::time::Duration::from_millis(500)
                    {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                if midiOutUnprepareHeader(*h, &mut *hdr, size) != 0 {
                    Box::leak(hdr);
                    Box::leak(data);
                }
            },
        }
    }

    /// Send many messages: one call through SVMS's batch API (when enabled) or the
    /// synth's `SendDirectDataBatch` export, otherwise one call per message.
    #[inline]
    pub fn send_batch(&self, msgs: &[u32]) {
        if DROP_WIDE.load(std::sync::atomic::Ordering::Relaxed) && msgs.iter().any(|&m| is_wide_note(m)) {
            let kept: Vec<u32> = msgs.iter().copied().filter(|&m| !is_wide_note(m)).collect();
            return self.send_batch_all(&kept);
        }
        self.send_batch_all(msgs)
    }

    #[inline]
    fn send_batch_all(&self, msgs: &[u32]) {
        #[cfg(test)]
        if matches!(self, Output::Closed) {
            if let Some(v) = CAPTURE.lock().unwrap().as_mut() {
                v.extend_from_slice(msgs);
            }
            if let Some(v) = CAPTURE_TIMED.lock().unwrap().as_mut() {
                let now = test_ns();
                v.extend(msgs.iter().map(|&m| (m, now)));
            }
            let ns = SIM_SYNTH_NS.load(std::sync::atomic::Ordering::Relaxed) as u64 * msgs.len() as u64;
            let start = std::time::Instant::now();
            while (start.elapsed().as_nanos() as u64) < ns {
                std::hint::spin_loop();
            }
            return;
        }
        match self {
            Output::Kdmapi(_, Some(s)) if s.batch.get() => {
                let mut events = s.scratch.borrow_mut();
                events.clear();
                events.extend(msgs.iter().map(|&m| svms::short_event(m)));
                s.link.send_batch(&events);
            }
            Output::Kdmapi(omni, _) if omni.send_batch.is_some() => {
                for chunk in msgs.chunks(u32::MAX as usize) {
                    unsafe { (omni.send_batch.unwrap())(chunk.as_ptr(), chunk.len() as u32) };
                }
            }
            _ => msgs.iter().for_each(|&m| self.send(m)),
        }
    }

    /// Whether `send_batch` uses a batch entry point.
    pub fn batched(&self) -> bool {
        match self {
            Output::Kdmapi(omni, svms) => {
                svms.as_ref().is_some_and(|s| s.batch.get()) || omni.send_batch.is_some()
            }
            _ => false,
        }
    }

    /// Submit through SVMS's batch API (if this is SVMS and it supports batches).
    pub fn set_svms_batch(&self, on: bool) {
        if let Output::Kdmapi(_, Some(s)) = self {
            s.batch.set(on && s.link.can_batch());
        }
    }

    /// Let SVMS take batches straight into its event pages (if it can).
    pub fn set_svms_direct(&self, on: bool) {
        if let Output::Kdmapi(_, Some(s)) = self {
            s.link.set_direct(on);
        }
    }

    /// The synth's own numbers over the last second (SVMS only).
    pub fn svms_stats(&self) -> Option<svms::Stats> {
        match self {
            Output::Kdmapi(_, Some(s)) => s.monitor.as_ref()?.stats.lock().unwrap().clone(),
            _ => None,
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        match self {
            Output::Closed => {}
            Output::Kdmapi(omni, svms) => {
                // Close the SVMS session (and its monitor) before the stream.
                *svms = None;
                unsafe { omni.term_stream() }
            }
            Output::WinMM(h) => unsafe {
                midiOutReset(*h);
                midiOutClose(*h);
            },
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn wide_notes_are_only_note_events_with_key_bit_7() {
        use crate::omnimidi::pack_short;
        assert!(super::is_wide_note(pack_short(0x90, 200, 100)));
        assert!(super::is_wide_note(pack_short(0x85, 255, 0)));
        assert!(!super::is_wide_note(pack_short(0x90, 127, 100)));
        assert!(!super::is_wide_note(pack_short(0xB0, 200, 5))); // not a note
        assert!(!super::is_wide_note(pack_short(0xA0, 200, 5)));
    }

    use super::*;

    #[test]
    fn a_batch_in_pieces_has_the_messages_and_timestamps_of_one_in_one_go() {
        let msgs: Vec<u32> = (0..5 * PIECE as u32 + 77).collect();
        let last = msgs.len() as u32;
        // Runs within a piece, over the ends of pieces, up to one exactly, and an empty one.
        let stamps = [(5, 10), (6, 10), (7, PIECE as u32 - 1), (8, PIECE as u32 + 1), (9, 2 * PIECE as u32), (11, last - 1), (12, last)];
        let mut want = vec![];
        for (i, &m) in msgs.iter().enumerate() {
            want.push((m, stamps.iter().find(|s| (i as u32) < s.1).unwrap().0));
        }
        let (mut got, mut sizes) = (vec![], vec![]);
        in_pieces(&msgs, &stamps, &mut vec![], |events| {
            sizes.push(events.len());
            got.extend(events.iter().map(|e| (e.packed_message, e.timestamp_qpc)));
        });
        assert!(got == want);
        assert_eq!(sizes, [PIECE, PIECE, PIECE, PIECE, PIECE, 77]);
        in_pieces(&[], &[], &mut vec![], |_| panic!("nothing to send"));
    }

    /// Needs a real SVMS: `SVMS_DLL=path\to\OmniMIDI.dll cargo test -- --ignored`.
    /// Plays a few velocity-1 notes through both submit paths.
    #[test]
    #[ignore]
    fn svms_monitor_sees_callbacks() {
        let dll = std::env::var("SVMS_DLL").expect("set SVMS_DLL");
        let omni = Arc::new(unsafe { OmniMIDI::load(Some(&dll)) }.unwrap());
        let log = std::env::temp_dir().join("kimrashi_svms_test.csv");
        let _ = std::fs::remove_file(&log);
        let clock = Arc::new(PlaybackClock::new());
        clock.set_running(0);
        let setup = SvmsSetup { clock, log: Arc::new(Mutex::new(Some(log.clone()))), batch: true, direct: true };
        let out = Output::open(&OutputChoice::Kdmapi, Some(&omni), &setup);
        assert!(matches!(&out, Output::Kdmapi(_, Some(s)) if s.batch.get()), "not SVMS, or no batch API");
        for i in 0..150u32 {
            out.set_svms_batch(i % 2 == 0);
            let key = 40 + (i % 40) as u8;
            out.send_batch(&[crate::omnimidi::pack_short(0x90, key, 1), crate::omnimidi::pack_short(0x80, key, 0)]);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let s = out.svms_stats().expect("no SVMS stats after 1.5 s");
        drop(out);
        assert!(s.callbacks > 0 && s.sample_rate > 0 && s.load_avg > 0.0, "{s:?}");
        let csv = std::fs::read_to_string(&log).unwrap();
        let rows: Vec<&str> = csv.lines().skip(1).collect();
        assert!(rows.len() >= s.callbacks as usize, "{} rows", rows.len());
        let ons: u64 = rows.iter().map(|r| r.split(',').nth(20).unwrap().parse::<u64>().unwrap()).sum();
        assert!(ons > 0, "no note-ons seen");
        println!("{s:#?}\n{} rows, {ons} note-ons", rows.len());
    }
}
