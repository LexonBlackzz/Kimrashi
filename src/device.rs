//! The system's MIDI outputs: WinMM devices on Windows (such as the Microsoft GS Wavetable Synth),
//! ALSA sequencer ports on Linux (FluidSynth, TiMidity and other synths that are running, and hardware).

#[cfg(windows)]
pub use winmm::*;
#[cfg(not(windows))]
pub use ports::*;

#[cfg(windows)]
mod winmm {
    use winapi::um::mmeapi::{
        midiOutClose, midiOutGetDevCapsW, midiOutGetNumDevs, midiOutLongMsg, midiOutOpen,
        midiOutPrepareHeader, midiOutReset, midiOutShortMsg, midiOutUnprepareHeader,
    };
    use winapi::um::mmsystem::{CALLBACK_NULL, HMIDIOUT, MIDIHDR, MIDIOUTCAPSW};

    const MHDR_DONE: u32 = 1;

    /// Every device's id and name.
    pub fn list() -> Vec<(u32, String)> {
        let mut found = Vec::new();
        for id in 0..unsafe { midiOutGetNumDevs() } {
            let mut caps: MIDIOUTCAPSW = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<MIDIOUTCAPSW>() as u32;
            if unsafe { midiOutGetDevCapsW(id as usize, &mut caps, size) } == 0 {
                let name = caps.szPname;
                let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
                found.push((id, String::from_utf16_lossy(&name[..len])));
            }
        }
        found
    }

    /// An open device. Closes itself on drop.
    pub struct Device(HMIDIOUT);

    impl Device {
        pub fn open(id: u32) -> Result<Self, String> {
            let mut h: HMIDIOUT = std::ptr::null_mut();
            match unsafe { midiOutOpen(&mut h, id, 0, 0, CALLBACK_NULL) } {
                0 => Ok(Self(h)),
                e => Err(format!("midiOutOpen({id}) failed ({e})")),
            }
        }

        #[inline]
        pub fn send(&self, msg: u32) {
            unsafe { midiOutShortMsg(self.0, msg) };
        }

        pub fn send_long(&self, bytes: &[u8]) {
            unsafe {
                // Boxed: a device that never finishes keeps the header (and its copy of
                // the bytes), so then both are leaked instead of freed under it.
                let mut data = bytes.to_vec().into_boxed_slice();
                let mut hdr: Box<MIDIHDR> = Box::new(std::mem::zeroed());
                hdr.lpData = data.as_mut_ptr() as *mut _;
                hdr.dwBufferLength = bytes.len() as u32;
                hdr.dwBytesRecorded = bytes.len() as u32;
                let size = std::mem::size_of::<MIDIHDR>() as u32;
                if midiOutPrepareHeader(self.0, &mut *hdr, size) != 0 {
                    return;
                }
                if midiOutLongMsg(self.0, &mut *hdr, size) == 0 {
                    // The device reads the buffer until it's done with it.
                    let start = std::time::Instant::now();
                    while std::ptr::addr_of!(hdr.dwFlags).read_unaligned() & MHDR_DONE == 0
                        && start.elapsed() < std::time::Duration::from_millis(500)
                    {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                if midiOutUnprepareHeader(self.0, &mut *hdr, size) != 0 {
                    Box::leak(hdr);
                    Box::leak(data);
                }
            }
        }

        /// Cut its voices.
        pub fn reset(&self) {
            unsafe { midiOutReset(self.0) };
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            self.reset();
            unsafe { midiOutClose(self.0) };
        }
    }
}

#[cfg(not(windows))]
mod ports {
    use midir::{MidiOutput, MidiOutputConnection, MidiOutputPort};
    use std::cell::RefCell;

    /// The ports with their names. "Midi Through", which plays nothing by itself, comes last: the first is the default.
    fn ports(midi: &MidiOutput) -> Vec<(MidiOutputPort, String)> {
        let mut found: Vec<_> = midi.ports().into_iter().filter_map(|p| Some((midi.port_name(&p).ok()?, p))).map(|(name, p)| (p, name)).collect();
        found.sort_by_key(|(_, name)| name.starts_with("Midi Through"));
        found
    }

    /// Every port's number and name.
    pub fn list() -> Vec<(u32, String)> {
        match MidiOutput::new("Kimrashi") {
            Ok(midi) => (0..).zip(ports(&midi).into_iter().map(|(_, name)| name)).collect(),
            Err(e) => {
                eprintln!("No MIDI ports: {e}");
                Vec::new()
            }
        }
    }

    /// A connected port. Closes itself on drop.
    // ponytail: a system call per message; ALSA's own output buffer if dense songs need more.
    pub struct Device(RefCell<MidiOutputConnection>);

    impl Device {
        pub fn open(id: u32) -> Result<Self, String> {
            let midi = MidiOutput::new("Kimrashi").map_err(|e| e.to_string())?;
            let (port, _) = ports(&midi).into_iter().nth(id as usize).ok_or("this MIDI port is gone")?;
            midi.connect(&port, "out").map(|c| Self(RefCell::new(c))).map_err(|e| e.to_string())
        }

        #[inline]
        pub fn send(&self, msg: u32) {
            self.send_long(&msg.to_le_bytes()[..short_len(msg as u8)]);
        }

        pub fn send_long(&self, bytes: &[u8]) {
            let _ = self.0.borrow_mut().send(bytes);
        }

        /// Cut its voices.
        pub fn reset(&self) {
            for channel in 0..16 {
                for control in [120, 121, 123] {
                    self.send(0xB0 | channel | control << 8);
                }
            }
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            self.reset();
        }
    }

    /// Bytes of a short message with this status.
    fn short_len(status: u8) -> usize {
        match status {
            0xC0..=0xDF | 0xF1 | 0xF3 => 2,
            0xF4..=0xFF => 1,
            _ => 3,
        }
    }

    #[test]
    fn short_messages_have_their_length() {
        assert_eq!([0x80, 0x9F, 0xB0, 0xC3, 0xD0, 0xE0, 0xF2, 0xF3, 0xF8].map(short_len), [3, 3, 3, 2, 2, 3, 3, 2, 1]);
    }
}
