//! Loading MIDI files from inside archives and compressed files, nested up to
//! `MAX_DEPTH` layers deep (e.g. a .mid.xz inside a .7z, or a .tar.zst).
//!
//! After each layer the output's first bytes say what it is: a MIDI is parsed, another
//! layer is unwrapped. Stream formats (gz, xz, zst, tar) and entries of zip/7z/rar files
//! are decompressed straight into the parser, so the uncompressed MIDI never exists in
//! full. Only a zip/7z/rar found *inside* another layer goes through a temporary file, still
//! compressed (those need random access). If a layer holds several candidates, the largest
//! is loaded.
//!
//! An xz layer whose streams repeat (see `scan_xz`) is not decoded copy by copy: if the
//! streams that made a MIDI track come back in a row, the track is counted, not read.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crossbeam_channel::{Receiver, Sender};

use crate::parser::{MidiFile, ParseError, Plain, Progress, Source};

/// Deepest nesting followed (guards against archive bombs).
const MAX_DEPTH: usize = 4;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Midi,
    Flp,
    Gz,
    Xz,
    Zstd,
    Tar,
    Zip,
    SevenZ,
    Rar,
    Midz,
}

impl Kind {
    /// What `head` (a stream's first bytes, up to 512) contains.
    fn sniff(head: &[u8]) -> Option<Kind> {
        Some(match head {
            [b'M', b'T', b'h', b'd', ..] => Kind::Midi,
            [b'F', b'L', b'h', b'd', ..] => Kind::Flp,
            [0x1F, 0x8B, ..] => Kind::Gz,
            [0xFD, b'7', b'z', b'X', b'Z', 0, ..] => Kind::Xz,
            [0x28, 0xB5, 0x2F, 0xFD, ..] => Kind::Zstd,
            [b'P', b'K', 3, 4, ..] => Kind::Zip,
            [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C, ..] => Kind::SevenZ,
            [b'R', b'a', b'r', b'!', 0x1A, 0x07, ..] => Kind::Rar,
            [b'M', b'I', b'D', b'Z', b'1'..=b'9', ..] => Kind::Midz,
            h if h.get(257..262) == Some(b"ustar") => Kind::Tar,
            _ => return None,
        })
    }

    #[allow(dead_code)]
    fn name(self) -> &'static str {
        match self {
            Kind::Midi => "mid",
            Kind::Flp => "flp",
            Kind::Gz => "gz",
            Kind::Xz => "xz",
            Kind::Zstd => "zst",
            Kind::Tar => "tar",
            Kind::Zip => "zip",
            Kind::SevenZ => "7z",
            Kind::Midz => "midz",
            Kind::Rar => "rar",
        }
    }
}

/// Counts bytes read from the file on disk, for the load progress bar.
struct Counting<'a, R> {
    inner: R,
    progress: &'a Progress,
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.progress.add(n as u64)?;
        Ok(n)
    }
}

impl<R: Seek> Seek for Counting<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Temporary files made so far (numbers them).
static TEMP_FILES: AtomicU32 = AtomicU32::new(0);

/// A temporary file, deleted on drop.
struct TempFile(PathBuf);

impl TempFile {
    fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join("kimrashi");
        std::fs::create_dir_all(&dir)?;
        let n = TEMP_FILES.fetch_add(1, Ordering::Relaxed);
        Ok(Self(dir.join(format!("{}_{n}.tmp", std::process::id()))))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What the unrar library unpacks, a piece (at most ~4 MB) at a time.
type RarPiece = std::io::Result<Vec<u8>>;

/// An entry of a rar as it is unpacked by `unrar_into` on another thread (the library calls
/// us with each piece; it can't be asked for the next). The channel holds few pieces, so
/// unpacking waits for the parser; dropping this stops it.
struct RarEntry<'a> {
    pieces: crossbeam_channel::Receiver<RarPiece>,
    piece: Cursor<Vec<u8>>,
    /// Bytes handed out, of how many, and the archive's size, which `progress` counts up to
    /// (the library reads the file itself, so what it has read isn't known).
    done: u64,
    size: u64,
    packed: u64,
    progress: &'a Progress,
}

impl Read for RarEntry<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut n = self.piece.read(buf)?;
        while n == 0 && !buf.is_empty() {
            let Ok(piece) = self.pieces.recv() else { return Ok(0) }; // the end
            self.piece = Cursor::new(piece?);
            n = self.piece.read(buf)?;
        }
        let at = |done: u64| (done.min(self.size) as u128 * self.packed as u128 / self.size.max(1) as u128) as u64;
        self.progress.add(at(self.done + n as u64) - at(self.done))?;
        self.done += n as u64;
        Ok(n)
    }
}

/// Threads unpacking a midz. As many blocks (64 MB unless packed with another size) are in memory, and for one
/// packed with `-m` about 100 MB more each.
fn midz_threads(ix: &midz::Index) -> usize {
    if ix.fast { 3 } else { 8 }
}

/// A file of a midz archive that isn't a MIDI (but something compressed), unpacked on other threads.
struct MidzEntry<'a> {
    inner: midz::Reader,
    done: u64,
    /// The archive's size, which `progress` counts up to.
    packed: u64,
    progress: &'a Progress,
}

impl Read for MidzEntry<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        let at = |done: u64| (done as u128 * self.packed as u128 / self.inner.len.max(1) as u128) as u64;
        self.progress.add(at(self.done + n as u64) - at(self.done))?;
        self.done += n as u64;
        Ok(n)
    }
}

/// How many threads should unpack the midz at `path`, and the (number, name, size) of each file in it, from its index.
fn midz_files(path: &Path) -> Result<(usize, Vec<(usize, String, u64)>), ParseError> {
    let ix = midz::Index::read(&mut BufReader::new(File::open(path)?)).map_err(err)?;
    let size = |units: &[u32]| units.iter().map(|&u| ix.units[u as usize].len as u64).sum();
    Ok((midz_threads(&ix), ix.files.iter().enumerate().map(|(i, (name, units))| (i, name.clone(), size(units))).collect()))
}

/// Unpack the entry `target` of the rar at `path` into `out`, ending with the error if there
/// is one. Calls the library directly: in its "test" mode it writes no file and passes the
/// data to a callback, which the `unrar` crate only offers as a `Vec` of the whole entry.
fn unrar_into(path: &Path, target: &Path, out: &crossbeam_channel::Sender<RarPiece>) {
    use unrar::error::{Code, UnrarError, When};
    use unrar_sys as sys;

    extern "C" fn callback(msg: sys::UINT, out: sys::LPARAM, p1: sys::LPARAM, p2: sys::LPARAM) -> std::os::raw::c_int {
        match msg {
            sys::UCM_PROCESSDATA => {
                // SAFETY: `out` is the sender given to RARSetCallback, alive until the archive is
                // closed; p1 and p2 are the piece's address and length, valid during this call.
                let (out, piece) = unsafe {
                    (&*(out as *const crossbeam_channel::Sender<RarPiece>), std::slice::from_raw_parts(p1 as *const u8, p2 as usize))
                };
                if out.send(Ok(piece.to_vec())).is_ok() { 0 } else { -1 } // -1: stop, nobody is reading
            }
            // The next volume is missing: stop (rather than ask for it).
            sys::UCM_CHANGEVOLUMEW if p2 == sys::RAR_VOL_ASK => -1,
            _ => 0,
        }
    }

    #[cfg(windows)]
    let name: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str()).chain([0]).collect();
    #[cfg(not(windows))]
    let name: Vec<u8> = path.as_os_str().as_encoded_bytes().iter().copied().chain([0]).collect();
    let check = |code, when| match Code::from(code).unwrap_or(Code::Unknown) {
        Code::Success => Ok(()),
        code => Err(UnrarError::from(code, when)),
    };
    let unpack = || {
        // SAFETY: `name` is null-terminated and, like `out`, outlives the handle, which is used
        // on this thread only and closed once.
        unsafe {
            let mut open = sys::OpenArchiveDataEx::new(name.as_ptr().cast(), sys::RAR_OM_EXTRACT);
            let rar = sys::RAROpenArchiveEx(&mut open);
            if rar.is_null() {
                return check(open.open_result as i32, When::Open);
            }
            sys::RARSetCallback(rar, Some(callback), out as *const _ as sys::LPARAM);
            let result = loop {
                let mut header = sys::HeaderDataEx::default();
                if let Err(e) = check(sys::RARReadHeaderEx(rar, &mut header), When::Read) {
                    break Err(e);
                }
                let found = unrar::FileHeader::from(header).filename == target;
                // (Skipping in a solid archive unpacks too, but passes nothing on.)
                let op = if found { sys::RAR_TEST } else { sys::RAR_SKIP };
                let done = check(sys::RARProcessFileW(rar, op, std::ptr::null(), std::ptr::null()), When::Process);
                if found || done.is_err() {
                    break done;
                }
            };
            sys::RARCloseArchive(rar);
            result
        }
    };
    if let Err(e) = unpack() {
        let _ = out.send(Err(std::io::Error::other(e.to_string())));
    }
}

/// A reader as the bytes of a MIDI file that has no repeats.
fn plain<'a, R: Read + 'a>(r: R) -> Box<dyn Source + 'a> {
    Box::new(Plain(r))
}

/// Seconds of an FL project packed first when `Progress::quick_flp` asks: enough for the
/// whole song to pack while they play (about 20 s for the Nuker 3).
const EARLY_SECS: f64 = 45.0;

/// An FL project's note track up to song tick `cut`, and a little past: it ends once a
/// batch of events reaching the cut is all read (a short read empties the reader's batch,
/// so the end falls between events). Notes sounding there are left unreleased.
struct Upto<'a> {
    r: flparser::TrackReader<'a>,
    cut: u64,
    ended: bool,
}

impl Read for Upto<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.ended {
            return Ok(0);
        }
        let n = self.r.read(buf)?;
        self.ended = self.r.tick() >= self.cut && n < buf.len();
        Ok(n)
    }
}

/// An FL project's note track as it is made, counting its progress into `Progress`'s
/// FL fields (song ticks done, summed over tracks, and notes written).
struct Watched<'a> {
    r: flparser::TrackReader<'a>,
    end: u64,
    tick: u64,
    notes: u64,
    progress: &'a Progress,
}

impl Read for Watched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::sync::atomic::Ordering::Relaxed;
        self.progress.add(0)?; // (fails once cancelled)
        let n = self.r.read(buf)?;
        let tick = if n == 0 { self.end } else { self.r.tick().min(self.end) };
        self.progress.flp_done.fetch_add(tick.saturating_sub(self.tick), Relaxed);
        self.progress.flp_notes.fetch_add(self.r.notes() - self.notes, Relaxed);
        (self.tick, self.notes) = (tick.max(self.tick), self.r.notes());
        Ok(n)
    }
}

/// `head` (bytes already taken from `rest`), then `rest`.
struct Prefixed<'a> {
    head: Cursor<Vec<u8>>,
    rest: Box<dyn Source + 'a>,
}

impl Read for Prefixed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.head.read(buf)? {
            0 => self.rest.read(buf),
            n => Ok(n),
        }
    }
}

impl Source for Prefixed<'_> {
    // `rest` counts bytes from the start of the whole stream, head included.
    fn extra_copies(&mut self, start: u64, end: u64) -> u64 {
        self.rest.extra_copies(start, end)
    }

    fn late_copies(&mut self) -> Vec<(u64, u64)> {
        self.rest.late_copies()
    }
}

fn err(e: impl std::fmt::Display) -> ParseError {
    e.to_string().into()
}

/// Whether an archive entry is worth opening: a MIDI, possibly compressed or archived.
fn is_candidate(name: &str) -> bool {
    let mut name = name.to_ascii_lowercase();
    while let Some(stripped) = [".gz", ".xz", ".zst", ".zstd"]
        .iter()
        .find_map(|ext| name.strip_suffix(ext))
    {
        name = stripped.to_owned();
    }
    [".mid", ".midi", ".midz", ".smf", ".kar", ".flp", ".zip", ".7z", ".rar", ".tar", ".tgz", ".txz"]
        .iter()
        .any(|ext| name.ends_with(ext))
}

/// Pick the candidate named `wanted` if there is one, else the largest, among
/// (id, name, size) entries.
fn pick<T>(entries: impl IntoIterator<Item = (T, String, u64)>, wanted: Option<&str>) -> Result<T, ParseError> {
    let mut cands: Vec<_> = entries.into_iter().filter(|(_, name, _)| is_candidate(name)).collect();
    if let Some(i) = wanted.and_then(|w| cands.iter().position(|(_, name, _)| name == w)) {
        return Ok(cands.swap_remove(i).0);
    }
    cands
        .into_iter()
        .max_by_key(|&(_, _, size)| size)
        .map(|(id, _, _)| id)
        .ok_or_else(|| "No MIDI file (.mid/.midi) in the archive".into())
}

/// The (name, uncompressed size) of every file in the zip, 7z, rar or midz at `path`, from its
/// directory alone (nothing is decompressed).
fn entries(path: &Path) -> Result<Vec<(String, u64)>, ParseError> {
    let mut out = Vec::new();
    match Kind::sniff(&read_head(path)?) {
        Some(Kind::Zip) => {
            let mut zip = zip::ZipArchive::new(BufReader::new(File::open(path)?)).map_err(err)?;
            for i in 0..zip.len() {
                let f = zip.by_index_raw(i).map_err(err)?;
                if f.is_file() {
                    out.push((f.name().map_err(err)?.into_owned(), f.size()));
                }
            }
        }
        Some(Kind::SevenZ) => {
            let archive = sevenz_rust2::Archive::open(path).map_err(err)?;
            out.extend(archive.files.iter().filter(|f| !f.is_directory()).map(|f| (f.name().to_owned(), f.size)));
        }
        Some(Kind::Rar) => {
            for header in unrar::Archive::new(path).open_for_listing().map_err(err)? {
                let header = header.map_err(err)?;
                if header.is_file() {
                    out.push((header.filename.to_string_lossy().into_owned(), header.unpacked_size));
                }
            }
        }
        Some(Kind::Midz) => out.extend(midz_files(path)?.1.into_iter().map(|(_, name, size)| (name, size))),
        _ => {}
    }
    Ok(out)
}

/// The MIDI candidates in the zip, 7z, rar or midz at `path`, largest first, when there are
/// at least two to choose from. Reads only the archive's directory.
pub fn choices(path: &Path) -> Vec<(String, u64)> {
    let Ok(mut list) = entries(path) else { return Vec::new() };
    list.retain(|(name, _)| is_candidate(name));
    list.sort_by(|a, b| b.1.cmp(&a.1));
    if list.len() < 2 { list.clear() }
    list
}

/// A block of an .xz file: where its stream begins, where it is itself, and its size unpacked.
struct XzBlock {
    stream: u64,
    at: u64,
    len: u64,
    size: u64,
}

/// The blocks of an .xz file, from the indexes of its streams (None if they can't be read;
/// callers then just stream).
fn xz_blocks(path: &Path) -> Option<Vec<XzBlock>> {
    let mut f = File::open(path).ok()?;
    let mut end = f.metadata().ok()?.len();
    let mut blocks = Vec::new(); // the last one first
    while end > 0 {
        let mut footer = [0u8; 12];
        f.seek(SeekFrom::Start(end.checked_sub(12)?)).ok()?;
        f.read_exact(&mut footer).ok()?;
        if footer[8..] == [0; 4] {
            end -= 4; // (streams may have zeros between them)
            continue;
        }
        if &footer[10..] != b"YZ" {
            return None;
        }
        let index_len = (u32::from_le_bytes(footer[4..8].try_into().ok()?) as u64 + 1) * 4;
        let index_at = end.checked_sub(12 + index_len)?;
        f.seek(SeekFrom::Start(index_at)).ok()?;
        let mut index = vec![0u8; index_len as usize];
        f.read_exact(&mut index).ok()?;
        // Index: 0x00, record count, then (unpadded size, uncompressed size) per block.
        if index[0] != 0 {
            return None;
        }
        let (count, mut i) = xz_vli(&index, 1)?;
        let mut sizes = Vec::new();
        for _ in 0..count {
            let (packed, next) = xz_vli(&index, i)?;
            let (size, next) = xz_vli(&index, next)?;
            i = next;
            sizes.push((packed.checked_add(3)? / 4 * 4, size));
        }
        let mut at = index_at;
        let stream = sizes.iter().try_fold(index_at, |at, b| at.checked_sub(b.0))?.checked_sub(12)?;
        for &(len, size) in sizes.iter().rev() {
            at -= len;
            blocks.push(XzBlock { stream, at, len, size });
        }
        end = stream;
    }
    blocks.reverse();
    Some(blocks)
}

/// Most unpacked bytes of an .xz file's blocks held at once (see `XzBlocks`).
const XZ_AHEAD: u64 = 1 << 30;

/// A piece of a block unpacked, and how many bytes of the file it took.
type Unpacked = std::io::Result<(Vec<u8>, u64)>;

/// An .xz file unpacked block by block, several at once: each has its own thread. What is
/// unpacked ahead of the reader waits in memory, so only for files whose blocks are not too big
/// (one written as one big block would need all of it).
struct XzBlocks<'a> {
    path: PathBuf,
    blocks: std::vec::IntoIter<XzBlock>,
    at_once: usize,
    /// The blocks under way, the one being read first, and how much of each is still to come.
    ahead: VecDeque<(Receiver<Unpacked>, u64)>,
    piece: Vec<u8>,
    pos: usize,
    /// Pieces that were read, to be filled again.
    spare: (Sender<Vec<u8>>, Receiver<Vec<u8>>),
    progress: &'a Progress,
}

impl<'a> XzBlocks<'a> {
    fn new(path: &Path, blocks: Vec<XzBlock>, at_once: usize, progress: &'a Progress) -> Self {
        let spare = crossbeam_channel::unbounded();
        Self { path: path.into(), blocks: blocks.into_iter(), at_once, ahead: VecDeque::new(), piece: Vec::new(), pos: 0, spare, progress }
    }

    /// Unpack a block to `out`, a piece at a time. The library checks it as it does whole files:
    /// all it is given is the stream's header and the block.
    fn unpack(path: &Path, block: &XzBlock, spare: &Receiver<Vec<u8>>, out: &Sender<Unpacked>) -> std::io::Result<()> {
        let mut f = File::open(path)?;
        let mut header = [0u8; 12];
        f.seek(SeekFrom::Start(block.stream))?;
        f.read_exact(&mut header)?;
        f.seek(SeekFrom::Start(block.at))?;
        let mut packed = BufReader::with_capacity(1 << 18, Cursor::new(header).chain(f.take(block.len)));
        let mut xz = liblzma::stream::Stream::new_stream_decoder(u64::MAX, 0)?;
        let mut told = 0;
        loop {
            let mut piece = spare.try_recv().unwrap_or_else(|_| Vec::with_capacity(1 << 20));
            piece.clear();
            let mut over = false;
            while piece.len() < piece.capacity() && !over {
                let input = packed.fill_buf()?;
                over = input.is_empty();
                let before = xz.total_in();
                xz.process_vec(input, &mut piece, liblzma::stream::Action::Run)?;
                packed.consume((xz.total_in() - before) as usize);
            }
            if over && (xz.total_in(), xz.total_out()) != (12 + block.len, block.size) {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            let read = xz.total_in() - told;
            told += read;
            if out.send(Ok((piece, read))).is_err() || over {
                return Ok(()); // (nobody reads on, or that was all)
            }
        }
    }
}

impl Read for XzBlocks<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.pos == self.piece.len() {
            while self.ahead.len() < self.at_once {
                let Some(block) = self.blocks.next() else { break };
                let (tx, rx) = crossbeam_channel::unbounded();
                self.ahead.push_back((rx, block.size));
                let (path, spare) = (self.path.clone(), self.spare.1.clone());
                std::thread::Builder::new().name("xz-block".into()).spawn(move || {
                    if let Err(e) = Self::unpack(&path, &block, &spare, &tx) {
                        let _ = tx.send(Err(e));
                    }
                })?;
            }
            let Some((pieces, left)) = self.ahead.front_mut() else { return Ok(0) };
            match pieces.recv() {
                Ok(piece) => {
                    let (piece, packed) = piece?;
                    self.progress.add(packed)?;
                    *left = left.saturating_sub(piece.len() as u64);
                    let _ = self.spare.0.send(std::mem::replace(&mut self.piece, piece));
                    self.pos = 0;
                }
                Err(_) if *left == 0 => drop(self.ahead.pop_front()),
                Err(_) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            }
        }
        let n = buf.len().min(self.piece.len() - self.pos);
        buf[..n].copy_from_slice(&self.piece[self.pos..][..n]);
        self.pos += n;
        Ok(n)
    }
}

fn read_head(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(512);
    File::open(path)?.take(512).read_to_end(&mut head)?;
    Ok(head)
}

// ------------------------------------------------------------------
// xz files made of streams that repeat
// ------------------------------------------------------------------
//
// An .xz file can be several streams back to back. If a MIDI's tracks are one track
// copied thousands of times, each copy compressed on its own (a track may be many streams
// long: a 4 GB track in 256 MB streams), the same streams come back in the same order, and
// what they decode to is the same. So each distinct stream is kept once, and when the
// MIDI parser finishes a track that is exactly some whole streams, the next time those
// streams come back in a row they are not decoded or parsed: the track is counted once
// more (see `Source::late_copies`). The order of the streams is never changed.
//
// A short layer is scanned whole first (which is what lets a layer of xz made of repeats
// of xz streams be seen through, see `xz_runs`). A long one (a TB of repeats) can't be: its
// first part is scanned, then the rest is scanned as the parser reads it.

const XZ_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0];
/// A stream longer than this is not compared with others (and a layer whose first stream
/// is longer is read as usual).
const XZ_STREAM_MAX: usize = 64 << 20;
/// Most bytes of distinct streams held while looking for repeats.
const XZ_STORE_MAX: usize = 256 << 20;
/// Bytes of streams scanned before the parser gets any; the rest of a longer layer is
/// scanned as it is read.
const XZ_SCAN_MAX: u64 = 512 << 20;
/// Copies of a track that must come back identical before the rest, if they are exactly
/// whole copies by size, are taken to be the same (see `RepeatedXz::trust_the_rest`).
const TRUST_AFTER: u64 = 8;
/// Most bytes of a layer held to read the size of the layer inside it from its indexes.
const XZ_INDEX_BUF: u64 = 1 << 30;
/// Longest track (in streams) and most distinct tracks looked for among later streams.
const TRACK_STREAMS_MAX: usize = 1 << 12;
const TRACKS_MAX: usize = 64;

/// Finds a stream among the distinct ones. Mostly it is the one before or the next in a
/// cycle (a plain compare); the rest are found by hash.
#[derive(Default)]
struct RunIndex {
    seen: HashMap<u64, usize>,
    last: usize,
}

impl RunIndex {
    fn hash(piece: &[u8]) -> u64 {
        let mut h = DefaultHasher::new();
        piece.hash(&mut h);
        h.finish()
    }

    fn find(&mut self, store: &[Vec<u8>], piece: &[u8]) -> Option<usize> {
        let guess = [self.last, (self.last + 1) % store.len().max(1)];
        let hit = guess
            .into_iter()
            .find(|&i| store.get(i).is_some_and(|s| s == piece))
            .or_else(|| self.seen.get(&Self::hash(piece)).copied().filter(|&i| store[i] == piece));
        if let Some(i) = hit {
            self.last = i;
        }
        hit
    }

    fn add(&mut self, piece: &[u8], at: usize) {
        self.seen.insert(Self::hash(piece), at);
        self.last = at;
    }
}

/// What `scan_xz` found.
enum XzScan<'a> {
    /// Some stream repeats: the layer, decoded stream by stream.
    Repeats(RepeatedXz<'a>),
    /// Nothing to gain: the bytes as they were (to decode as usual).
    Plain(Box<dyn Read + 'a>),
}

/// The bytes of the streams `order` names (each with its count in a row), then `then`.
struct Expanded<R> {
    store: Vec<Vec<u8>>,
    order: Vec<(usize, u64)>,
    run: usize,
    copy: u64,
    pos: usize,
    then: R,
}

impl<R: Read> Read for Expanded<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while let Some(&(id, count)) = self.order.get(self.run) {
            let bytes = &self.store[id];
            if self.pos < bytes.len() {
                let n = buf.len().min(bytes.len() - self.pos);
                buf[..n].copy_from_slice(&bytes[self.pos..][..n]);
                self.pos += n;
                return Ok(n);
            }
            self.pos = 0;
            self.copy += 1;
            if self.copy >= count {
                self.copy = 0;
                self.run += 1;
            }
        }
        self.then.read(buf)
    }
}

/// Positions of `XZ_MAGIC` in `bytes[from..]`.
fn magics(bytes: &[u8], from: usize) -> Vec<usize> {
    let rest = bytes.get(from..).unwrap_or_default();
    memchr::memmem::find_iter(rest, &XZ_MAGIC).map(|i| from + i).collect()
}

/// A finished stream's bytes, up to its footer (a stream may be followed by padding).
fn stream_end(piece: &[u8]) -> Option<usize> {
    let end = piece.iter().rposition(|&b| b != 0)? + 1;
    (end >= 32 && piece[end - 2..end] == *b"YZ").then_some(end)
}

enum Piece {
    Stream(Vec<u8>),
    /// The layer ended after whole streams.
    End,
    /// What follows isn't a whole xz stream (or is too long to hold): `into_rest`.
    Rest,
}

/// A layer read as xz streams back to back, one at a time.
struct Pull<'a> {
    r: Box<dyn Read + 'a>,
    /// Told how much is read (and a cancel stops the read).
    progress: Option<&'a Progress>,
    /// Bytes read past the streams handed out; starts with an xz magic.
    cur: Vec<u8>,
    block: Vec<u8>,
    ready: VecDeque<Vec<u8>>,
    /// Bytes of the streams handed out so far.
    yielded: u64,
    eof: bool,
    rest: bool,
}

impl<'a> Pull<'a> {
    fn new(r: Box<dyn Read + 'a>, progress: Option<&'a Progress>) -> Self {
        Self { r, progress, cur: Vec::new(), block: vec![0u8; 1 << 20], ready: VecDeque::new(), yielded: 0, eof: false, rest: false }
    }

    fn next(&mut self) -> std::io::Result<Piece> {
        loop {
            if let Some(p) = self.ready.pop_front() {
                self.yielded += p.len() as u64;
                return Ok(Piece::Stream(p));
            }
            if self.rest {
                return Ok(Piece::Rest);
            }
            if self.eof && self.cur.is_empty() {
                return Ok(Piece::End);
            }
            self.fill()?;
        }
    }

    fn fill(&mut self) -> std::io::Result<()> {
        let n = self.r.read(&mut self.block)?;
        if let Some(p) = self.progress {
            p.add(0)?; // fails if cancelled: the file itself isn't being read any more
            p.scan_done.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        }
        let from = self.cur.len().saturating_sub(XZ_MAGIC.len() - 1).max(1);
        self.cur.extend_from_slice(&self.block[..n]);
        self.eof = n == 0;
        if self.cur.is_empty() || (self.cur.len() < XZ_MAGIC.len() && !self.eof) {
            return Ok(()); // a short read
        }
        if self.cur.len() < XZ_MAGIC.len() || self.cur[..XZ_MAGIC.len()] != XZ_MAGIC {
            self.rest = true; // not an xz stream (or no more of them)
            return Ok(());
        }
        // Everything before the last magic found is whole streams.
        let starts = magics(&self.cur, from);
        let mut done = 0;
        for w in 0..starts.len() + usize::from(self.eof) {
            let end = starts.get(w).copied().unwrap_or(self.cur.len());
            let piece = &self.cur[done..end];
            if stream_end(piece).is_none() {
                if end < self.cur.len() {
                    continue; // a magic inside the stream's data, not the next stream
                }
                self.rest = true; // not a stream, or cut off
                break;
            }
            self.ready.push_back(piece.to_vec());
            done = end;
        }
        self.cur.drain(..done);
        if self.cur.len() > XZ_STREAM_MAX {
            self.rest = true;
        }
        Ok(())
    }

    /// The bytes not handed out as streams.
    fn into_rest(self) -> Box<dyn Read + 'a> {
        let mut head: Vec<u8> = self.ready.into_iter().flatten().collect();
        head.extend_from_slice(&self.cur);
        Box::new(Cursor::new(head).chain(self.r))
    }
}

/// For the benchmark: run the scan's streaming and comparing over `layer`; its bytes.
pub fn bench_scan(layer: &[u8]) -> u64 {
    let mut pull = Pull::new(Box::new(Cursor::new(layer)), None);
    let (mut store, mut index, mut bytes): (Vec<Vec<u8>>, RunIndex, u64) = (Vec::new(), RunIndex::default(), 0);
    while let Ok(Piece::Stream(p)) = pull.next() {
        bytes += p.len() as u64;
        if index.find(&store, &p).is_none() {
            index.add(&p, store.len());
            store.push(p);
        }
    }
    bytes
}

/// Read `r` as xz streams back to back, keeping each distinct stream once.
/// (`total`: how many bytes the layer is, if known.)
fn scan_xz<'a, R: Read + 'a>(r: R, progress: Option<&'a Progress>, total: Option<u64>) -> std::io::Result<XzScan<'a>> {
    scan_xz_within(r, XZ_SCAN_MAX, progress, total)
}

fn scan_xz_within<'a, R: Read + 'a>(
    r: R,
    budget: u64,
    progress: Option<&'a Progress>,
    total: Option<u64>,
) -> std::io::Result<XzScan<'a>> {
    let mut pull = Pull::new(Box::new(r), progress);
    let mut store: Vec<Vec<u8>> = Vec::new();
    // The streams in order, as (which, how many times in a row).
    let mut order: Vec<(usize, u64)> = Vec::new();
    let mut index = RunIndex::default();
    let (mut stored, mut scanned) = (0usize, 0u64);
    let plain = |store, order, then| XzScan::Plain(Box::new(Expanded { store, order, run: 0, copy: 0, pos: 0, then }));
    loop {
        match pull.next()? {
            Piece::Stream(piece) => {
                scanned += piece.len() as u64;
                let id = index.find(&store, &piece).unwrap_or_else(|| {
                    stored += piece.len();
                    index.add(&piece, store.len());
                    store.push(piece);
                    store.len() - 1
                });
                match order.last_mut() {
                    Some((last, count)) if *last == id => *count += 1,
                    _ => order.push((id, 1)),
                }
                if stored > XZ_STORE_MAX {
                    return Ok(plain(store, order, pull.into_rest()));
                }
                if scanned > budget {
                    // A long layer: the rest is scanned as the parser reads it.
                    let mut repeated = RepeatedXz::new(store, order, Some((pull, index)));
                    repeated.layer_total = total;
                    return Ok(XzScan::Repeats(repeated));
                }
            }
            Piece::End => {
                if store.len() == order.len() && order.iter().all(|o| o.1 == 1) {
                    return Ok(plain(store, order, Box::new(std::io::empty())));
                }
                return Ok(XzScan::Repeats(RepeatedXz::new(store, order, None)));
            }
            Piece::Rest => return Ok(plain(store, order, pull.into_rest())),
        }
    }
}

/// A track that was exactly these streams, and how many more times they came back.
struct Reg {
    ids: Vec<usize>,
    /// Where the track began in the decoded bytes.
    start: u64,
    extra: u64,
}

/// The decoded bytes of a layer of xz streams, leaving out the repeats of tracks the
/// parser has seen whole.
struct RepeatedXz<'a> {
    store: Vec<Vec<u8>>,
    /// The scanned streams in order (which, how many times in a row), and how far
    /// `next_id` is through them.
    order: Vec<(usize, u64)>,
    at: usize,
    given: u64,
    /// The rest of the layer, scanned as it is needed.
    more: Option<(Pull<'a>, RunIndex)>,
    /// Bytes of distinct streams kept.
    stored: usize,
    /// Streams read ahead, to see whether a known track follows.
    pending: VecDeque<usize>,
    decoder: Option<Box<dyn Read>>,
    /// Decoded bytes handed out so far.
    pos: u64,
    /// A byte read ahead to see whether the decoder was at its end.
    peeked: Option<u8>,
    /// Where each stream handed out since the last track ended began, and which it was.
    log: Vec<(u64, usize)>,
    tracks: Vec<Reg>,
    /// What the layer turned out to hold after its last stream.
    tail: Option<Box<dyn Read + 'a>>,
    /// How many bytes the layer is, if known.
    layer_total: Option<u64>,
    /// The stream decoded last, and what it decodes to once it came a second time in a row
    /// (None if that is too much to keep).
    again: Option<(usize, Option<std::sync::Arc<[u8]>>)>,
}

/// Most bytes kept of a stream that is decoded over and over.
const AGAIN_MAX: u64 = 16 << 20;

impl<'a> RepeatedXz<'a> {
    fn new(store: Vec<Vec<u8>>, order: Vec<(usize, u64)>, more: Option<(Pull<'a>, RunIndex)>) -> Self {
        let stored = store.iter().map(|s| s.len()).sum();
        Self {
            store,
            order,
            at: 0,
            given: 0,
            more,
            stored,
            pending: VecDeque::new(),
            decoder: None,
            pos: 0,
            peeked: None,
            log: Vec::new(),
            tracks: Vec::new(),
            tail: None,
            layer_total: None,
            again: None,
        }
    }

    /// Streams with the number of times each comes in a row (as `xz_runs` hands them).
    fn from_runs(runs: Vec<(Vec<u8>, u64)>) -> Self {
        let (mut store, mut order, mut index) = (Vec::new(), Vec::new(), RunIndex::default());
        for (bytes, count) in runs {
            let id = index.find(&store, &bytes).unwrap_or_else(|| {
                index.add(&bytes, store.len());
                store.push(bytes);
                store.len() - 1
            });
            order.push((id, count));
        }
        Self::new(store, order, None)
    }

    fn decode(bytes: &[u8]) -> Box<dyn Read> {
        let end = stream_end(bytes).unwrap_or(bytes.len());
        Box::new(liblzma::read::XzDecoder::new_multi_decoder(Cursor::new(bytes[..end].to_vec())))
    }

    /// Stream `id` decoded. One that comes many times in a row is only decoded twice.
    fn decoded(&mut self, id: usize) -> Box<dyn Read> {
        match &self.again {
            Some((last, Some(bytes))) if *last == id => Box::new(Cursor::new(bytes.clone())),
            Some((last, None)) if *last == id => {
                let mut bytes = Vec::new();
                // (what is wrong with it shows when it is decoded as usual)
                let whole = Self::decode(&self.store[id]).take(AGAIN_MAX + 1).read_to_end(&mut bytes).is_ok_and(|n| n as u64 <= AGAIN_MAX);
                if !whole {
                    return Self::decode(&self.store[id]);
                }
                let bytes: std::sync::Arc<[u8]> = bytes.into();
                self.again = Some((id, Some(bytes.clone())));
                Box::new(Cursor::new(bytes))
            }
            _ => {
                self.again = Some((id, None));
                Self::decode(&self.store[id])
            }
        }
    }

    /// The next stream of the layer, or None at its end.
    fn next_id(&mut self) -> std::io::Result<Option<usize>> {
        while let Some(&(id, count)) = self.order.get(self.at) {
            if self.given < count {
                self.given += 1;
                return Ok(Some(id));
            }
            self.at += 1;
            self.given = 0;
        }
        let Some((pull, index)) = &mut self.more else { return Ok(None) };
        match pull.next()? {
            Piece::Stream(piece) => {
                if let Some(id) = index.find(&self.store, &piece) {
                    return Ok(Some(id));
                }
                if self.stored + piece.len() > XZ_STORE_MAX {
                    // Too much to keep: the rest is read as it comes.
                    let (pull, _) = self.more.take().unwrap();
                    self.tail = Some(Box::new(liblzma::read::XzDecoder::new_multi_decoder(Cursor::new(piece).chain(pull.into_rest()))));
                    return Ok(None);
                }
                self.stored += piece.len();
                index.add(&piece, self.store.len());
                self.store.push(piece);
                Ok(Some(self.store.len() - 1))
            }
            Piece::End => {
                self.more = None;
                Ok(None)
            }
            Piece::Rest => {
                let (pull, _) = self.more.take().unwrap();
                self.tail = Some(Box::new(liblzma::read::XzDecoder::new_multi_decoder(pull.into_rest())));
                Ok(None)
            }
        }
    }

    /// The next stream that has to be read: the tracks that came back whole before it are
    /// counted, not returned. None at the end of the streams.
    fn next_piece(&mut self) -> std::io::Result<Option<usize>> {
        loop {
            let want = self.tracks.iter().map(|t| t.ids.len()).max().unwrap_or(1);
            while self.pending.len() < want {
                match self.next_id()? {
                    Some(id) => self.pending.push_back(id),
                    None => break,
                }
            }
            let pending = &self.pending;
            let known = self.tracks.iter().position(|t| pending.len() >= t.ids.len() && pending.iter().zip(&t.ids).all(|(a, b)| a == b));
            let Some(at) = known else { return Ok(self.pending.pop_front()) };
            self.tracks[at].extra += 1;
            self.pending.drain(..self.tracks[at].ids.len());
            self.trust_the_rest(at);
        }
    }

    /// A track has come back several times, identical. If what is left of the layer is
    /// exactly a whole number of copies of it by size, take them to be copies (without
    /// reading them): a file that isn't would have to differ without changing a size.
    /// (Setting `verify_all` reads them all, which for a TB of repeats takes a while.)
    fn trust_the_rest(&mut self, at: usize) {
        let Some((pull, _)) = &self.more else { return };
        let (Some(total), Some(p)) = (self.layer_total, pull.progress) else { return };
        let all_taken = self.at >= self.order.len() || (self.at + 1 == self.order.len() && self.given == self.order[self.at].1);
        let t = &self.tracks[at];
        if t.extra < TRUST_AFTER || !self.pending.is_empty() || !all_taken || p.verify_all.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let unit: u64 = t.ids.iter().map(|&i| self.store[i].len() as u64).sum();
        let left = total.saturating_sub(pull.yielded);
        if unit == 0 || left % unit != 0 {
            return; // not whole copies: read on
        }
        let n = left / unit;
        p.trusted_tracks.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        self.tracks[at].extra += n;
        self.more = None;
    }
}

impl Read for RepeatedXz<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(b) = self.peeked.take() {
            buf[0] = b;
            self.pos += 1;
            return Ok(1);
        }
        loop {
            if self.decoder.is_none() {
                let Some(id) = self.next_piece()? else {
                    let Some(tail) = &mut self.tail else { return Ok(0) };
                    let n = tail.read(buf)?;
                    self.pos += n as u64;
                    return Ok(n);
                };
                self.log.push((self.pos, id));
                self.decoder = Some(self.decoded(id));
            }
            let n = self.decoder.as_mut().unwrap().read(buf)?;
            if n > 0 {
                self.pos += n as u64;
                return Ok(n);
            }
            self.decoder = None; // this stream is done: the next
        }
    }
}

impl Source for RepeatedXz<'_> {
    // When every stream decodes to exactly one xz stream (a layer of xz made of repeats of
    // xz streams), the layer above is those streams, each repeated as often as it is:
    // known without producing a byte of the repeats.
    fn xz_runs(&mut self) -> Option<Vec<(Vec<u8>, u64)>> {
        if self.more.is_some() || self.tail.is_some() || self.decoder.is_some() || self.peeked.is_some() {
            return None;
        }
        if (self.at, self.given, self.pos) != (0, 0, 0) || !self.pending.is_empty() {
            return None;
        }
        let mut out: Vec<(Vec<u8>, u64)> = Vec::new();
        let mut stored = 0;
        for &(id, count) in &self.order {
            let mut decoder = Self::decode(&self.store[id]);
            let mut magic = [0u8; 6];
            decoder.read_exact(&mut magic).ok().filter(|_| magic == XZ_MAGIC)?;
            let mut bytes = magic.to_vec();
            decoder.take(XZ_STREAM_MAX as u64 + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() > XZ_STREAM_MAX || stream_end(&bytes).is_none() || !magics(&bytes, 1).is_empty() {
                return None;
            }
            stored += bytes.len();
            if stored > XZ_STORE_MAX {
                return None;
            }
            match out.last_mut() {
                Some((last, n)) if *last == bytes => *n += count,
                _ => out.push((bytes, count)),
            }
        }
        Some(out)
    }

    fn extra_copies(&mut self, start: u64, end: u64) -> u64 {
        // A track that is exactly whole streams: it began with one and ends with the one
        // being read. Those streams, back in a row later, are another copy.
        if self.pos == end && self.peeked.is_none() {
            if let Ok(first) = self.log.binary_search_by_key(&start, |e| e.0) {
                let at_end = match &mut self.decoder {
                    Some(decoder) => {
                        let mut next = [0u8; 1];
                        match decoder.read(&mut next) {
                            Ok(0) => true,
                            Ok(_) => {
                                self.peeked = Some(next[0]); // more follows: not one track
                                false
                            }
                            Err(_) => false,
                        }
                    }
                    None => true,
                };
                let ids: Vec<usize> = self.log[first..].iter().map(|e| e.1).collect();
                if at_end && ids.len() <= TRACK_STREAMS_MAX && self.tracks.len() < TRACKS_MAX && !self.tracks.iter().any(|t| t.ids == ids) {
                    if let Some(p) = self.more.as_ref().and_then(|m| m.0.progress) {
                        if self.tracks.is_empty() {
                            let unit = ids.iter().map(|&i| self.store[i].len() as u64).sum();
                            p.scan_unit.store(unit, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    self.tracks.push(Reg { ids, start, extra: 0 });
                }
            }
        }
        self.log.retain(|e| e.0 >= end);
        0
    }

    fn late_copies(&mut self) -> Vec<(u64, u64)> {
        self.tracks.iter().filter(|t| t.extra > 0).map(|t| (t.start, t.extra)).collect()
    }
}

/// The variable-length integer at `b[i..]` of an xz index, and where it ends.
fn xz_vli(b: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for shift in (0..63).step_by(7) {
        let c = *b.get(i)?;
        i += 1;
        v |= u64::from(c & 0x7F) << shift;
        if c & 0x80 == 0 {
            return Some((v, i));
        }
    }
    None
}

/// How many bytes the xz streams in `buf` decode to, from their indexes (nothing is
/// decoded).
fn xz_total(buf: &[u8]) -> Option<u64> {
    let (mut end, mut total) = (buf.len(), 0u64);
    loop {
        while end >= 4 && buf[end - 4..end] == [0; 4] {
            end -= 4; // stream padding
        }
        if end == 0 {
            return Some(total);
        }
        if end < 32 || buf[end - 2..end] != *b"YZ" {
            return None;
        }
        let index_len = (u32::from_le_bytes(buf[end - 8..end - 4].try_into().ok()?) as usize + 1) * 4;
        let index = buf.get(end.checked_sub(12 + index_len)?..end - 12)?;
        if index[0] != 0 {
            return None;
        }
        let (blocks, mut i) = xz_vli(index, 1)?;
        let mut blocks_len = 0usize;
        for _ in 0..blocks {
            let (unpadded, j) = xz_vli(index, i)?;
            let (size, k) = xz_vli(index, j)?;
            (blocks_len, total, i) = (blocks_len + (unpadded as usize + 3) / 4 * 4, total + size, k);
        }
        end = end.checked_sub(12 + blocks_len + index_len + 12)?;
    }
}

/// `r` with the size of what it decodes to (as xz), if it can be read into memory to look:
/// that tells how long a layer is before a byte of it is read.
fn with_xz_total<'a>(mut r: Box<dyn Read + 'a>) -> std::io::Result<(Box<dyn Read + 'a>, Option<u64>)> {
    let mut buf = Vec::new();
    (&mut r).take(XZ_INDEX_BUF + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > XZ_INDEX_BUF {
        return Ok((Box::new(Cursor::new(buf).chain(r)), None));
    }
    let total = xz_total(&buf);
    Ok((Box::new(Cursor::new(buf)), total))
}

/// What songs and the archives they come in are called.
pub const EXTENSIONS: [&str; 13] = ["mid", "midi", "midz", "flp", "zip", "7z", "rar", "xz", "gz", "zst", "tar", "tgz", "txz"];

/// Load the MIDI inside the archive or compressed file at `path`.
pub fn open(path: &Path, vel_levels: u8, progress: &Progress) -> Result<MidiFile, ParseError> {
    let size = std::fs::metadata(path)?.len();
    let mut ctx = Ctx { vel_levels, progress, layers: Vec::new(), layer_total: None };
    let mut midi = ctx.file(path, 0)?;
    midi.source = Some((ctx.layers.join(" › "), size));
    Ok(midi)
}

/// The first MIDI in a zip that is cut off, so that the list of its files is gone (it is at the end): each file also
/// has a header, right before its data. `wanted`: the one of this name.
// ponytail: only stored and deflated files (what everybody makes), and the first, not the largest: nothing says how
// large those behind it are.
fn zip_front<'a>(mut r: impl BufRead + 'a, wanted: Option<&str>) -> std::io::Result<Box<dyn Read + 'a>> {
    loop {
        // (what may be between two files isn't worth knowing)
        let mut last = [0; 4];
        while last != *b"PK\x03\x04" {
            last.rotate_left(1);
            r.read_exact(&mut last[3..])?;
        }
        let mut h = [0; 26];
        r.read_exact(&mut h)?;
        let short = |at: usize| u16::from_le_bytes([h[at], h[at + 1]]);
        let (flags, method) = (short(2), short(4));
        let packed = u32::from_le_bytes([h[14], h[15], h[16], h[17]]) as u64;
        let mut name = vec![0; short(22) as usize];
        r.read_exact(&mut name)?;
        std::io::copy(&mut r.by_ref().take(short(24) as u64), &mut std::io::sink())?;
        // Its size is not in the header if whoever made it didn't know it yet, or if it is huge.
        let size = if flags & 8 != 0 || packed == u32::MAX as u64 { u64::MAX } else { packed };
        let name = String::from_utf8_lossy(&name);
        if flags & 1 == 0 && matches!(method, 0 | 8) && wanted.map_or_else(|| is_candidate(&name), |w| w == name) {
            return Ok(if method == 0 { Box::new(r.take(size)) } else { Box::new(flate2::bufread::DeflateDecoder::new(r)) });
        }
        if size != u64::MAX {
            std::io::copy(&mut r.by_ref().take(size), &mut std::io::sink())?;
        } else if method == 8 && flags & 1 == 0 {
            std::io::copy(&mut flate2::bufread::DeflateDecoder::new(&mut r), &mut std::io::sink())?;
        }
    }
}

/// Where the data of a 7z begins.
const SEVENZ_DATA: u64 = 32;

/// Largest distance to a repeat taken for possible when a 7z can't say (7-Zip has 16 MB to 256 MB unless told
/// otherwise). So much memory is used at most.
const SEVENZ_DICT: u32 = 1 << 30;

/// Ways to read the data of a 7z that is cut off, so that what says how it is packed is gone (it is at the end): with
/// LZMA2, with LZMA as everybody has it, and as it is (which may be zstd). `None`: there are no more.
fn sevenz_guess<'a>(r: impl BufRead + 'a, way: usize) -> Option<std::io::Result<Box<dyn Read + 'a>>> {
    use liblzma::stream::{Filters, LzmaOptions, Stream};
    let unpack = |lzma2: bool| {
        let mut opts = LzmaOptions::new_preset(6)?; // (3 literal context bits, 0 literal position bits, 2 position bits)
        opts.dict_size(SEVENZ_DICT);
        let mut filters = Filters::new();
        if lzma2 { filters.lzma2(&opts) } else { filters.lzma1(&opts) };
        Stream::new_raw_decoder(&filters).map_err(std::io::Error::from)
    };
    Some(match way {
        0 | 1 => unpack(way == 0).map(|s| Box::new(liblzma::bufread::XzDecoder::new_stream(r, s)) as Box<dyn Read>),
        2 => Ok(Box::new(r)),
        _ => return None,
    })
}

struct Ctx<'a> {
    vel_levels: u8,
    progress: &'a Progress,
    /// The formats unwrapped so far, outermost first.
    layers: Vec<&'static str>,
    /// How many bytes the layer about to be read is, when the layer before it said (see
    /// `with_xz_total`).
    layer_total: Option<u64>,
}

impl<'a> Ctx<'a> {
    fn layer(&mut self, name: &'static str) {
        self.layers.push(name);
        if let Ok(mut s) = self.progress.layers.lock() {
            *s = self.layers.join(" › ");
        }
    }

    fn reader(&self, path: &Path) -> Result<Counting<'a, BufReader<File>>, ParseError> {
        Ok(Counting {
            inner: BufReader::with_capacity(1 << 20, File::open(path)?),
            progress: self.progress,
        })
    }

    /// The entry the user chose in the outermost archive, if any (see `choices`).
    fn wanted(&self, depth: usize) -> Option<String> {
        if depth > 0 { return None }
        self.progress.entry.lock().ok()?.clone()
    }

    /// A layer on disk. Seekable formats are handled here; the rest stream.
    fn file(&mut self, path: &Path, depth: usize) -> Result<MidiFile, ParseError> {
        if depth > MAX_DEPTH {
            return Err("Archive nested too deeply".into());
        }
        let kind = Kind::sniff(&read_head(path)?)
            .ok_or("Not a MIDI file or a supported archive (midz, zip, 7z, rar, xz, gz, zst, tar)")?;
        match kind {
            Kind::Midi => MidiFile::open_and_parse(path, self.vel_levels, self.progress),
            Kind::Flp => {
                let size = std::fs::metadata(path)?.len();
                self.flp(self.reader(path)?, Some(size))
            }
            Kind::Xz => {
                self.layer("xz");
                // A file that is one stream repeated many times is read specially.
                if let XzScan::Repeats(repeated) = scan_xz(self.reader(path)?, Some(self.progress), None)? {
                    return self.stream(Box::new(repeated), depth + 1);
                }
                let blocks = xz_blocks(path).unwrap_or_default();
                self.layer_total = (!blocks.is_empty()).then(|| blocks.iter().map(|b| b.size).sum());
                let largest = blocks.iter().map(|b| b.size).max().unwrap_or(0).max(1);
                let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
                let at_once = ((XZ_AHEAD / largest) as usize).min(cores).min(blocks.len());
                if at_once > 1 {
                    return self.stream(plain(XzBlocks::new(path, blocks, at_once, self.progress)), depth + 1);
                }
                let xz = liblzma::read::XzDecoder::new_multi_decoder(self.reader(path)?);
                self.stream(plain(xz), depth + 1)
            }
            Kind::Gz | Kind::Zstd | Kind::Tar => {
                let r = self.reader(path)?;
                self.stream(plain(r), depth)
            }
            Kind::Zip => {
                self.layer("zip");
                let mut zip = match zip::ZipArchive::new(self.reader(path)?) {
                    Ok(zip) => zip,
                    Err(e) => {
                        // (what was read on the way there doesn't count for the progress bar)
                        self.progress.bytes.store(0, Ordering::Relaxed);
                        let wanted = self.wanted(depth);
                        let front = zip_front(BufReader::new(self.reader(path)?), wanted.as_deref()).map_err(|_| err(e))?;
                        return self.stream(plain(front), depth + 1);
                    }
                };
                let mut entries = Vec::new();
                for i in 0..zip.len() {
                    let f = zip.by_index_raw(i).map_err(err)?;
                    if f.is_file() {
                        entries.push((i, f.name().map_err(err)?.into_owned(), f.size()));
                    }
                }
                let index = pick(entries, self.wanted(depth).as_deref())?;
                let entry = zip.by_index(index).map_err(err)?;
                self.stream(plain(entry), depth + 1)
            }
            Kind::SevenZ => {
                self.layer("7z");
                let mut archive = match sevenz_rust2::ArchiveReader::new(self.reader(path)?, sevenz_rust2::Password::empty()) {
                    Ok(archive) => archive,
                    Err(e) => {
                        for way in 0.. {
                            self.progress.bytes.store(0, Ordering::Relaxed);
                            let mut r = self.reader(path)?;
                            r.seek(SeekFrom::Start(SEVENZ_DATA))?;
                            let Some(r) = sevenz_guess(BufReader::new(r), way) else { break };
                            let Ok(mut r) = r else { continue };
                            // The right way gives something known.
                            let mut head = Vec::new();
                            let _ = r.by_ref().take(512).read_to_end(&mut head);
                            if Kind::sniff(&head).is_some() {
                                return self.stream(plain(Cursor::new(head).chain(r)), depth + 1);
                            }
                        }
                        return Err(err(e));
                    }
                };
                // The multi-threaded LZMA2 decoder holds each independent unit's whole
                // output in memory, and a stream with few resets is one unit: a 7z of
                // tightly compressed MIDI then needs gigabytes (tens of GB for the 10
                // billion note one). One thread decodes through a dictionary-sized window.
                archive.set_thread_count(1);
                let target = pick(
                    archive
                        .archive()
                        .files
                        .iter()
                        .filter(|f| !f.is_directory())
                        .map(|f| (f.name().to_owned(), f.name().to_owned(), f.size)),
                    self.wanted(depth).as_deref(),
                )?;
                let solid = archive.archive().is_solid;
                let mut result = None;
                archive
                    .for_each_entries(|entry, reader| {
                        if entry.name() == target {
                            result = Some(self.stream(plain(reader), depth + 1));
                            return Ok(false); // done
                        }
                        // Solid archives must decode what comes before: the next entry
                        // starts where this one's data ends, read or not.
                        if solid {
                            std::io::copy(reader, &mut std::io::sink())?;
                        }
                        Ok(true)
                    })
                    .map_err(err)?;
                result.unwrap_or_else(|| Err("MIDI file not found while extracting".into()))
            }
            Kind::Midz => {
                self.layer("midz");
                let (threads, files) = midz_files(path)?;
                let file = pick(files, self.wanted(depth).as_deref())?;
                let packed = std::fs::metadata(path)?.len();
                let open = || File::open(path).map(BufReader::new);
                let (mut song, tracks) = midz::Reader::unique(open()?, file, threads).map_err(err)?;
                // (copied: whoever holds a piece of a block keeps it in memory, and the next one may have to wait for that)
                let head = song.unit().map_err(err)?.filter(|h| h.len() == 14 && h.starts_with(b"MThd")).map(|h| h.to_vec());
                if let Some(head) = head {
                    return MidiFile::parse_midz(&head, song, &tracks, packed, self.vel_levels, self.progress);
                }
                drop(song);
                let inner = midz::Reader::new(open()?, file, threads).map_err(err)?;
                self.stream(plain(MidzEntry { inner, done: 0, packed, progress: self.progress }), depth + 1)
            }
            Kind::Rar => {
                self.layer("rar");
                let mut entries = Vec::new();
                for header in unrar::Archive::new(path).open_for_listing().map_err(err)? {
                    let header = header.map_err(err)?;
                    if header.is_file() {
                        let name = header.filename.to_string_lossy().into_owned();
                        entries.push(((header.filename.clone(), header.unpacked_size), name, header.unpacked_size));
                    }
                }
                let (target, size) = pick(entries, self.wanted(depth).as_deref())?;
                let packed = std::fs::metadata(path)?.len();
                std::thread::scope(|s| {
                    let (tx, pieces) = crossbeam_channel::bounded(2);
                    s.spawn(move || unrar_into(path, &target, &tx));
                    let entry = RarEntry { pieces, piece: Cursor::default(), done: 0, size, packed, progress: self.progress };
                    self.stream(plain(entry), depth + 1)
                })
            }
        }
    }

    /// An FL Studio project: read whole (flparser needs it in memory), then each note
    /// track packed straight from the MIDI bytes flparser makes for it as they are read,
    /// all tracks in parallel; the same tracks as FL's own MIDI export. `size` (if known)
    /// avoids regrowing.
    fn flp(&mut self, mut r: impl Read, size: Option<u64>) -> Result<MidiFile, ParseError> {
        use std::sync::atomic::Ordering::Relaxed;
        self.layer("flp");
        let p = self.progress;
        let stage = |s| {
            if let Ok(mut st) = p.flp_stage.lock() {
                *st = s;
            }
            p.flp_done.store(0, Relaxed);
        };

        stage("Reading");
        p.flp_total.store(size.unwrap_or(0), Relaxed);
        let mut bytes = Vec::with_capacity(size.unwrap_or(0) as usize);
        while r.by_ref().take(1 << 24).read_to_end(&mut bytes)? > 0 {
            p.flp_done.store(bytes.len() as u64, Relaxed);
            p.add(0)?; // (fails once cancelled)
        }

        stage("Parsing");
        let project = flparser::Project::parse_progress(&bytes, &mut |d, t| {
            p.flp_done.store(d, Relaxed);
            p.flp_total.store(t, Relaxed);
        })?;
        drop(bytes);
        let pattern_notes: usize = project.patterns.values().map(|p| p.notes.len()).sum();
        if let Ok(mut s) = p.flp_stats.lock() {
            *s = format!(
                "FL {} · {} channels · {} patterns · {} clips · {} pattern notes · {} BPM{}",
                project.version.trim_end_matches('\0'),
                project.channels.len(),
                project.patterns.len(),
                project.clips.len(),
                crate::si(pattern_notes as f64),
                project.tempo,
                match project.tempo_clips.len() {
                    0 => String::new(),
                    n => format!(" · {n} tempo clips"),
                },
            );
        }

        stage("Packing");
        let chans = project.used_channels();
        // ponytail: flparser's private song end, for the percentage only (tracks run on a
        // little past it, to FL's render tail).
        let end = project.clips.iter().map(|c| c.pos as u64 + c.len as u64).max().unwrap_or(0).max(1);
        p.flp_total.store(end * chans.len() as u64, Relaxed);
        let small = |data: Vec<u8>| -> Box<dyn Read + Send + '_> { Box::new(Cursor::new(data)) };
        if p.quick_flp.load(Relaxed) {
            // ponytail: the cut is EARLY_SECS at the project's base tempo; tempo automation
            // makes it longer or shorter.
            let cut = (EARLY_SECS * project.tempo / 60.0 * project.ppq as f64) as u64;
            let mut tracks = vec![small(project.time_sig_track()), small(project.tempo_track_data())];
            for &c in &chans {
                tracks.push(Box::new(Upto { r: project.track_reader(c), cut, ended: false }));
            }
            let early = MidiFile::from_tracks(project.ppq, tracks, self.vel_levels, &Progress::default())?;
            if let Ok(mut e) = p.early.lock() {
                *e = Some((early, cut));
            }
        }
        let mut tracks = vec![small(project.time_sig_track()), small(project.tempo_track_data())];
        for &c in &chans {
            tracks.push(Box::new(Watched { r: project.track_reader(c), end, tick: 0, notes: 0, progress: p }));
        }
        let midi = MidiFile::from_tracks(project.ppq, tracks, self.vel_levels, p);
        stage("");
        midi
    }

    /// A layer arriving as a stream: peek at its first bytes and continue accordingly.
    fn stream(&mut self, mut r: Box<dyn Source + '_>, depth: usize) -> Result<MidiFile, ParseError> {
        if depth > MAX_DEPTH {
            return Err("Archive nested too deeply".into());
        }
        let total = self.layer_total.take();
        if let Some(runs) = r.xz_runs() {
            self.layer("xz");
            return self.stream(Box::new(RepeatedXz::from_runs(runs)), depth + 1);
        }
        let mut head = Vec::with_capacity(512);
        (&mut r).take(512).read_to_end(&mut head)?;
        let kind = Kind::sniff(&head).ok_or("Not a MIDI file or a supported archive")?;
        let mut r: Box<dyn Source + '_> = Box::new(Prefixed { head: Cursor::new(head), rest: r });
        match kind {
            Kind::Midi => MidiFile::parse_stream(r, self.vel_levels, self.progress),
            Kind::Flp => self.flp(r, total),
            Kind::Gz => {
                self.layer("gz");
                self.stream(plain(flate2::read::MultiGzDecoder::new(r)), depth + 1)
            }
            Kind::Xz => {
                self.layer("xz");
                match scan_xz(r, Some(self.progress), total)? {
                    XzScan::Repeats(repeated) => self.stream(Box::new(repeated), depth + 1),
                    XzScan::Plain(bytes) => {
                        let (bytes, inner) = with_xz_total(bytes)?;
                        self.layer_total = inner;
                        self.stream(plain(liblzma::read::XzDecoder::new_multi_decoder(bytes)), depth + 1)
                    }
                }
            }
            Kind::Zstd => {
                self.layer("zst");
                let mut zst = zstd::stream::read::Decoder::new(r)?;
                // Allow the large windows `zstd --long` / `--ultra` produce (up to 2 GB).
                zst.window_log_max(31)?;
                self.stream(plain(zst), depth + 1)
            }
            Kind::Tar => {
                self.layer("tar");
                // Sequential, so the first candidate is used (sizes aren't known ahead).
                let mut tar = tar::Archive::new(r);
                for entry in tar.entries()? {
                    let entry = entry?;
                    let name = entry.path()?.to_string_lossy().into_owned();
                    if entry.header().entry_type().is_file() && is_candidate(&name) {
                        return self.stream(plain(entry), depth + 1);
                    }
                }
                Err("No MIDI file (.mid/.midi) in the archive".into())
            }
            Kind::Zip | Kind::SevenZ | Kind::Rar | Kind::Midz => {
                // These are opened as files: spool this layer to a temporary file.
                let tmp = TempFile::new()?;
                std::io::copy(&mut r, &mut File::create(&tmp.0)?)?;
                self.file(&tmp.0, depth + 1)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_flp_cut_short_plays_the_same_notes_up_to_the_cut() {
        use crate::parser::Record;
        // (tick, channel, key, velocity) of every note starting before `cut`, by track
        let starts = |m: &MidiFile, cut: u64| -> Vec<Vec<(u64, u8, u8, u8)>> {
            (0..m.tracks.len())
                .map(|i| {
                    let mut out = Vec::new();
                    for (tick, e) in m.track(i).records() {
                        if let (Record::Note { ch, key, vel, .. }, true) = (e, tick < cut) {
                            out.push((tick, ch, key, vel));
                        }
                    }
                    out.sort();
                    out
                })
                .collect()
        };
        let mut checked = 0;
        for e in std::fs::read_dir("../flparser/samples").into_iter().flatten().flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "flp") {
                continue;
            }
            let project = flparser::Project::parse(&std::fs::read(&path).unwrap()).unwrap();
            let end = project.clips.iter().map(|c| c.pos as u64 + c.len as u64).max().unwrap_or(0);
            let load = |cut: Option<u64>| {
                let small = |d: Vec<u8>| -> Box<dyn Read + Send + '_> { Box::new(Cursor::new(d)) };
                let mut tracks = vec![small(project.time_sig_track()), small(project.tempo_track_data())];
                for c in project.used_channels() {
                    let r = project.track_reader(c);
                    tracks.push(match cut {
                        Some(cut) => Box::new(Upto { r, cut, ended: false }),
                        None => Box::new(r),
                    });
                }
                MidiFile::from_tracks(project.ppq, tracks, 127, &Progress::default()).unwrap()
            };
            let (whole, cut) = (load(None), end / 2);
            let early = load(Some(cut));
            assert_eq!(early.tracks.len(), whole.tracks.len(), "{path:?}");
            assert_eq!(starts(&early, cut), starts(&whole, cut), "{path:?}");
            checked += 1;
        }
        // (the samples' tracks each fit one 64 kB batch of flparser's, so none actually
        // ends early: this checks the cut keeps what comes before it, not the cutting)
        assert!(checked > 0 || !Path::new("../flparser/samples").exists());
    }

    #[test]
    fn flp_plays_the_notes_of_fls_own_export() {
        use crate::parser::Record;
        // (FL8's exporter ends every note a tick early; flparser keeps the full length.)
        let notes = |m: &MidiFile, cut: u32| -> Vec<Vec<(u64, u8, u8, u8, Option<u32>)>> {
            (0..m.tracks.len())
                .map(|i| {
                    let mut out = Vec::new();
                    for (tick, e) in m.track(i).records() {
                        if let Record::Note { ch, key, vel, dur } = e {
                            out.push((tick, ch, key, vel, dur.map(|d| d - cut)));
                        }
                    }
                    out.sort();
                    out
                })
                .filter(|t| !t.is_empty())
                .collect()
        };
        let dir = Path::new("../flparser/samples");
        let mut checked = 0;
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let flp = e.path();
            let mid = flp.with_extension("mid");
            if flp.extension().is_some_and(|x| x == "flp") && mid.exists() {
                let load = |p: &Path, pr: &Progress| MidiFile::open_and_parse(p, 127, pr).unwrap();
                let progress = Progress::default();
                let (got, want) = (load(&flp, &progress), load(&mid, &Progress::default()));
                assert!(progress.flp_stats.lock().unwrap().starts_with("FL "), "{flp:?}");
                assert!(progress.flp_stage.lock().unwrap().is_empty());
                assert_eq!(got.note_count, want.note_count, "{flp:?}");
                let fl8 = flp.to_string_lossy().contains("(FL8Export)") as u32;
                assert_eq!(notes(&got, fl8), notes(&want, 0), "{flp:?}");
                checked += 1;
            }
        }
        assert!(checked > 0 || !dir.exists());
    }

    use super::*;
    use std::io::Write;

    fn gz(data: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn archives_load_like_the_plain_file() {
        // Two tracks: a C major chord, then a tempo change and a held note.
        let mut midi = b"MThd".to_vec();
        midi.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, 2, 0, 96]);
        for trk in [
            &[0, 0x90, 60, 100, 0, 64, 90, 0, 67, 80, 0x60, 0x80, 60, 0, 0, 64, 0, 0, 67, 0][..],
            &[0, 0xFF, 0x51, 3, 0x07, 0xA1, 0x20, 0x10, 0x91, 40, 70][..],
        ] {
            midi.extend_from_slice(b"MTrk");
            midi.extend_from_slice(&(trk.len() as u32).to_be_bytes());
            midi.extend_from_slice(trk);
        }
        let dir = std::env::temp_dir().join(format!("fmp_archive_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let load = |name: &str| MidiFile::open_and_parse(dir.join(name), 127, &Progress::default());

        std::fs::write(dir.join("plain.mid"), &midi).unwrap();
        std::fs::write(dir.join("song.gz"), gz(&midi)).unwrap();
        std::fs::write(dir.join("song.zst"), zstd::encode_all(&midi[..], 3).unwrap()).unwrap();

        // zip: a decoy text file, a smaller MIDI, and the song compressed inside the zip
        let mut zip = zip::ZipWriter::new(File::create(dir.join("song.zip")).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("readme.txt", opts).unwrap();
        zip.write_all(b"not a midi").unwrap();
        zip.start_file("small.mid", opts).unwrap();
        zip.write_all(&midi[..14]).unwrap();
        zip.start_file("song.mid.gz", opts).unwrap();
        zip.write_all(&gz(&midi)).unwrap(); // largest candidate, and another layer
        zip.finish().unwrap();

        // 7z, solid (the smaller MIDI first must be skipped over) and not
        use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};
        let mut sz = ArchiveWriter::create(dir.join("solid.7z")).unwrap();
        sz.push_archive_entries(
            vec![ArchiveEntry::new_file("a_small.mid"), ArchiveEntry::new_file("b_song.mid")],
            vec![SourceReader::from(&midi[..14]), SourceReader::from(&midi[..])],
        )
        .unwrap();
        sz.finish().unwrap();
        let mut sz = ArchiveWriter::create(dir.join("separate.7z")).unwrap();
        sz.push_archive_entry(ArchiveEntry::new_file("a_small.mid"), Some(&midi[..14])).unwrap();
        sz.push_archive_entry(ArchiveEntry::new_file("b_song.mid"), Some(&midi[..])).unwrap();
        sz.finish().unwrap();
        // 7z with a zstd coder
        let mut sz = ArchiveWriter::create(dir.join("zstd.7z")).unwrap();
        sz.set_content_methods(vec![sevenz_rust2::encoder_options::ZstandardOptions::default().into()]);
        sz.push_archive_entry(ArchiveEntry::new_file("song.mid"), Some(&midi[..])).unwrap();
        sz.finish().unwrap();

        // midz: the song after a smaller MIDI
        let mut packed = Vec::new();
        let files: Vec<(String, Box<dyn Read>)> =
            vec![("a_small.mid".into(), Box::new(&midi[..14])), ("b_song.mid".into(), Box::new(&midi[..]))];
        midz::pack(files, &mut packed, 1 << 20, 2, false, &|_| ()).unwrap();
        std::fs::write(dir.join("song.midz"), &packed).unwrap();
        let mut packed = Vec::new();
        midz::pack(vec![("song.mid.gz".into(), Box::new(Cursor::new(gz(&midi))) as Box<dyn Read>)], &mut packed, 1 << 20, 2, true, &|_| ()).unwrap();
        std::fs::write(dir.join("gz.midz"), &packed).unwrap();

        // tar.gz: a tar holding the song, gzipped
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(midi.len() as u64);
        header.set_cksum();
        tar.append_data(&mut header, "song.mid", &midi[..]).unwrap();
        std::fs::write(dir.join("song.tar.gz"), gz(&tar.into_inner().unwrap())).unwrap();
        std::fs::write(dir.join("text.txt"), b"hello").unwrap();

        let plain = load("plain.mid").unwrap();
        assert_eq!(plain.note_count, 4);
        for (name, layers) in [
            ("song.gz", "gz"),
            ("song.zst", "zst"),
            ("song.zip", "zip › gz"),
            ("solid.7z", "7z"),
            ("separate.7z", "7z"),
            ("zstd.7z", "7z"),
            ("song.tar.gz", "gz › tar"),
            ("song.midz", "midz"),
            ("gz.midz", "midz › gz"),
        ] {
            let m = load(name).unwrap();
            assert_eq!(m.tracks.len(), plain.tracks.len(), "{name}");
            assert!((0..m.tracks.len()).all(|i| m.track(i).records().eq(plain.track(i).records())), "{name}");
            assert_eq!(
                (m.note_count, m.end_tick, &m.tempos),
                (plain.note_count, plain.end_tick, &plain.tempos)
            );
            assert_eq!(m.source.map(|s| s.0).as_deref(), Some(layers));
        }
        assert!(load("text.txt").is_err());

        // Several MIDIs: listed largest first, and the one named is loaded instead.
        let names = |f: &str| choices(&dir.join(f)).into_iter().map(|e| e.0).collect::<Vec<_>>();
        assert_eq!(names("song.zip"), ["song.mid.gz", "small.mid"]);
        assert_eq!(names("solid.7z"), ["b_song.mid", "a_small.mid"]);
        assert_eq!(names("song.midz"), ["b_song.mid", "a_small.mid"]);
        assert!(names("zstd.7z").is_empty() && names("plain.mid").is_empty());
        for (f, small) in [("song.zip", "small.mid"), ("solid.7z", "a_small.mid"), ("separate.7z", "a_small.mid"), ("song.midz", "a_small.mid")] {
            let progress = Progress::default();
            *progress.entry.lock().unwrap() = Some(small.into());
            // The small one is a bare header promising two tracks.
            let e = MidiFile::open_and_parse(dir.join(f), 127, &progress).err().expect(f);
            assert!(e.to_string().contains("Truncated"), "{f}: {e}");
        }

        // A cancelled load fails at its next read, from a plain file or an archive.
        for name in ["plain.mid", "song.gz", "song.zip", "solid.7z", "song.midz"] {
            let progress = Progress::default();
            progress.cancel();
            let e = MidiFile::open_and_parse(dir.join(name), 127, &progress).err().expect(name);
            assert!(e.to_string().contains("cancelled"), "{name}: {e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What says which files are in a zip and a 7z is at the end. If that is gone, the MIDI is still there up to the cut.
    #[test]
    fn a_zip_or_7z_that_is_cut_off_loads_what_is_there() {
        use sevenz_rust2::{encoder_options::*, ArchiveEntry, ArchiveWriter, EncoderConfiguration};
        // (nothing repeats, so half the archive is half the notes)
        let mut random = 1u32;
        let mut body = |_| -> Vec<u8> {
            (0..60_000u32).flat_map(|i| {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let k = (random >> 24) as u8 & 0x7F;
                [1, 0x90, k, 1 + (i % 90) as u8, 1, 0x80, k, 0]
            }).collect()
        };
        let mut song = b"MThd\0\0\0\x06\0\x01\0\x03\0\x60".to_vec();
        for t in 0..3 {
            let body = body(t);
            song.extend(b"MTrk");
            song.extend((body.len() as u32).to_be_bytes());
            song.extend(body);
        }
        let plain = MidiFile::parse_stream(Plain(&song[..]), 127, &Progress::default()).unwrap();
        let text: Vec<u8> = (0..50_000u32).map(|i| (i.wrapping_mul(i) >> 7) as u8).collect();

        // A zip with something else first: its sizes in the headers, or behind the data (as when written to a pipe).
        let zip = |method, stream: bool| {
            let opts = zip::write::SimpleFileOptions::default().compression_method(method);
            let files = [("cover.jpg", &text[..]), ("a song.mid", &song[..])];
            if stream {
                let mut zip = zip::ZipWriter::new_stream(Vec::new());
                for (name, data) in files {
                    zip.start_file(name, opts).unwrap();
                    zip.write_all(data).unwrap();
                }
                zip.finish().unwrap().into_inner()
            } else {
                let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
                for (name, data) in files {
                    zip.start_file(name, opts).unwrap();
                    zip.write_all(data).unwrap();
                }
                zip.finish().unwrap().into_inner()
            }
        };
        let sevenz = |method: EncoderConfiguration| {
            let mut sz = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
            sz.set_content_methods(vec![method]);
            sz.push_archive_entry(ArchiveEntry::new_file("song.mid"), Some(&song[..])).unwrap();
            sz.finish().unwrap().into_inner()
        };
        let path = std::env::temp_dir().join(format!("fmp_cut_archive_test_{}", std::process::id()));
        let load = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            MidiFile::open_and_parse(&path, 127, &Progress::default())
        };
        for (name, layer, file) in [
            ("deflated", "zip", zip(zip::CompressionMethod::Deflated, false)),
            ("deflated to a pipe", "zip", zip(zip::CompressionMethod::Deflated, true)),
            ("stored", "zip", zip(zip::CompressionMethod::Stored, false)),
            ("lzma2", "7z", sevenz(Lzma2Options::from_level(5).into())),
            ("lzma", "7z", sevenz(LzmaOptions::from_level(5).into())),
            ("zstd", "7z", sevenz(ZstandardOptions::default().into())),
        ] {
            assert_eq!(load(&file).unwrap().note_count, plain.note_count, "{name}");
            let m = load(&file[..file.len() * 3 / 4]).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(m.note_count > plain.note_count / 2 && m.note_count < plain.note_count, "{name}: {} notes", m.note_count);
            assert!(m.damage.is_some(), "{name}");
            assert!(m.source.unwrap().0.starts_with(layer), "{name}");
            // Only the end of the list is gone: every note is there.
            let m = load(&file[..file.len() - 9]).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(m.note_count, plain.note_count, "{name}");
            // Nothing of the song is there.
            assert!(load(&file[..40]).is_err(), "{name}");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_rar_entry_streams_into_the_parser() {
        // Solid: a_small.mid (the first 14 bytes of the song), then b_song.mid, 12 MB, so it
        // comes in several pieces. Three tracks of 4096 runs up the keys.
        let rar = include_bytes!("testdata/solid.rar");
        let mut song = b"MThd".to_vec();
        song.extend_from_slice(&[0, 0, 0, 6, 0, 1, 0, 3, 0, 96]);
        for t in 0..3u8 {
            let body = (0..128u8).flat_map(|k| [1, 0x90 | t, k, 100, 1, 0x80 | t, k, 0]).collect::<Vec<_>>().repeat(4096);
            song.extend_from_slice(b"MTrk");
            song.extend_from_slice(&(body.len() as u32).to_be_bytes());
            song.extend_from_slice(&body);
        }
        let dir = std::env::temp_dir().join(format!("fmp_rar_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("solid ♪.rar");
        std::fs::write(&path, rar).unwrap();
        // (no other test makes temporary files)
        let temp_files = TEMP_FILES.load(Ordering::Relaxed);

        let want = MidiFile::parse_stream(Plain(&song[..]), 127, &Progress::default()).unwrap();
        let progress = Progress::default();
        let got = MidiFile::open_and_parse(&path, 127, &progress).unwrap();
        assert_eq!(got.note_count, 3 * 128 * 4096);
        assert_eq!((got.tracks.len(), got.end_tick), (want.tracks.len(), want.end_tick));
        // (Which chunk has which number depends on what the threads store first.)
        assert!((0..3).all(|i| got.track(i).records().eq(want.track(i).records())));
        assert_eq!(got.source, Some(("rar".into(), rar.len() as u64)));
        // The bar runs over the archive's size, however much comes out of it.
        assert_eq!(progress.bytes.load(Ordering::Relaxed), rar.len() as u64);

        // The entry asked for, not the largest: a bare header promising three tracks.
        let progress = Progress::default();
        *progress.entry.lock().unwrap() = Some("a_small.mid".into());
        let e = MidiFile::open_and_parse(&path, 127, &progress).err().unwrap();
        assert!(e.to_string().contains("Truncated"), "{e}");

        // Cancelled: the unpacking stops too (or this would hang).
        let progress = Progress::default();
        progress.cancel();
        let e = MidiFile::open_and_parse(&path, 127, &progress).err().unwrap();
        assert!(e.to_string().contains("cancelled"), "{e}");

        // Damage is still found, by the checksum if by nothing else.
        let mut bad = rar.to_vec();
        bad[30_000] ^= 0x10;
        std::fs::write(&path, bad).unwrap();
        assert!(MidiFile::open_and_parse(&path, 127, &Progress::default()).unwrap().damage.is_some());

        assert_eq!(TEMP_FILES.load(Ordering::Relaxed), temp_files, "unpacked to disk");

        // A midz inside another layer does go through one. (Here, as the count above must not see it.)
        let mut packed = Vec::new();
        midz::pack(vec![("song.mid".into(), Box::new(&song[..]) as Box<dyn Read>)], &mut packed, 1 << 20, 2, true, &|_| ()).unwrap();
        let path = dir.join("song.midz.gz");
        std::fs::write(&path, gz(&packed)).unwrap();
        let got = MidiFile::open_and_parse(&path, 127, &Progress::default()).unwrap();
        assert!((0..3).all(|i| got.track(i).records().eq(want.track(i).records())));
        assert_eq!(got.source.map(|s| s.0).as_deref(), Some("gz › midz"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn xz(data: &[u8]) -> Vec<u8> {
        let mut w = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(1)).unwrap();
        w.write_all(data).unwrap();
        w.finish().unwrap()
    }

    /// An MTrk chunk of `notes` notes starting at `key0`.
    fn track(key0: u8, notes: u32) -> Vec<u8> {
        let mut body = vec![];
        for i in 0..notes {
            body.extend_from_slice(&[0x01, 0x90, key0 + (i % 40) as u8, 100, 0x05, 0x80, key0 + (i % 40) as u8, 0]);
        }
        body.extend_from_slice(&[0, 0xFF, 0x2F, 0]);
        let mut chunk = b"MTrk".to_vec();
        chunk.extend_from_slice(&(body.len() as u32).to_be_bytes());
        chunk.extend_from_slice(&body);
        chunk
    }

    fn header(tracks: u16) -> Vec<u8> {
        let mut h = b"MThd".to_vec();
        h.extend_from_slice(&[0, 0, 0, 6, 0, 1]);
        h.extend_from_slice(&tracks.to_be_bytes());
        h.extend_from_slice(&[0, 96]);
        h
    }

    #[test]
    fn repeats_in_a_midz_are_not_read_again() {
        // a and b, then both again and again, never next to themselves; huge is cut into several units
        let dir = std::env::temp_dir().join(format!("fmp_midz_repeat_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (first, a, b, huge) = (track(20, 50), track(30, 300), track(60, 200), track(10, 200_000));
        let mut plain = [header(14), first.clone()].concat();
        for _ in 0..4 {
            plain.extend_from_slice(&[&a[..], &b, &huge].concat());
        }
        plain.extend_from_slice(&first);
        std::fs::write(dir.join("plain.mid"), &plain).unwrap();
        let want = MidiFile::open_and_parse(dir.join("plain.mid"), 127, &Progress::default()).unwrap();
        for fast in [true, false] {
            let mut packed = Vec::new();
            midz::pack(vec![("song.mid".into(), Box::new(&plain[..]) as Box<dyn Read>)], &mut packed, 1 << 20, 2, fast, &|_| ()).unwrap();
            let path = dir.join("song.midz");
            std::fs::write(&path, &packed).unwrap();
            let (inner, _) = midz::Reader::unique(Cursor::new(packed.clone()), 0, 2).unwrap();
            assert_eq!(inner.len as usize, 14 + first.len() + a.len() + b.len() + huge.len());
            let progress = Progress::default();
            let got = MidiFile::open_and_parse(&path, 127, &progress).unwrap();
            assert!((0..14).all(|i| got.track(i).records().eq(want.track(i).records())));
            assert_eq!((&got.track_origin, &got.track_copies), (&want.track_origin, &want.track_copies));
            assert_eq!((got.note_count, got.file_bytes, got.end_tick), (want.note_count, want.file_bytes, want.end_tick));
            assert_eq!((got.source_tracks, got.note_tracks, got.logical_bytes), (want.source_tracks, want.note_tracks, want.logical_bytes));
            assert_eq!(progress.bytes.load(Ordering::Relaxed), packed.len() as u64);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cycles_of_xz_streams_are_counted_per_stream() {
        let dir = std::env::temp_dir().join(format!("fmp_xz_cycle_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (first, a, b) = (track(20, 50), track(30, 300), track(60, 200));
        // first, then (a b) five times: a and b are never next to themselves.
        let mut plain = header(11);
        plain.extend_from_slice(&first);
        let mut streams = xz(&[&header(11)[..], &first].concat());
        for _ in 0..5 {
            plain.extend_from_slice(&[&a[..], &b].concat());
            streams.extend_from_slice(&[xz(&a), xz(&b)].concat());
        }
        std::fs::write(dir.join("plain.mid"), &plain).unwrap();
        std::fs::write(dir.join("cycle.mid.xz"), &streams).unwrap();
        let load = |name: &str| MidiFile::open_and_parse(dir.join(name), 127, &Progress::default()).unwrap();
        let (want, got) = (load("plain.mid"), load("cycle.mid.xz"));
        assert_eq!(got.track_copies, [1, 5, 5]);
        assert_eq!((got.tracks.len(), got.source_tracks), (3, 11));
        assert_eq!((got.note_count, got.file_bytes, got.end_tick), (want.note_count, want.file_bytes, want.end_tick));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_track_of_several_streams_that_repeats_is_counted() {
        // The real file's shape: each track is several xz streams (cut anywhere), and the
        // same streams come back for every copy. Read whole or as the layer is scanned.
        let (first, t) = (track(20, 50), track(30, 300));
        let (x, y) = (t.len() / 3, t.len() * 2 / 3 + 1);
        let mut plain = header(7);
        plain.extend_from_slice(&first);
        let mut streams = xz(&[&header(7)[..], &first].concat());
        for _ in 0..6 {
            plain.extend_from_slice(&t);
            streams.extend_from_slice(&[xz(&t[..x]), xz(&t[x..y]), xz(&t[y..])].concat());
        }
        let want = MidiFile::parse_stream(Box::new(Plain(Cursor::new(plain))), 127, &Progress::default()).unwrap();
        for budget in [XZ_SCAN_MAX, 0] {
            let XzScan::Repeats(r) = scan_xz_within(Cursor::new(streams.clone()), budget, None, None).unwrap() else { panic!() };
            let got = MidiFile::parse_stream(Box::new(r), 127, &Progress::default()).unwrap();
            assert_eq!(got.track_copies, [1, 6], "budget {budget}");
            assert_eq!((got.note_count, got.file_bytes, got.end_tick), (want.note_count, want.file_bytes, want.end_tick));
        }
    }

    #[test]
    fn a_long_layer_is_scanned_as_it_is_read() {
        // Scanned up front for 0 bytes: everything after the first stream is found while
        // the parser reads. Whole tracks that repeat are counted; pairs are read.
        let (first, a, b) = (track(20, 50), track(30, 300), track(60, 200));
        let load = |streams: &[u8]| {
            let XzScan::Repeats(r) = scan_xz_within(Cursor::new(streams.to_vec()), 0, None, None).unwrap() else { panic!() };
            MidiFile::parse_stream(Box::new(r), 127, &Progress::default()).unwrap()
        };
        let mut streams = xz(&[&header(11)[..], &first].concat());
        let mut plain = header(11);
        plain.extend_from_slice(&first);
        for _ in 0..5 {
            plain.extend_from_slice(&[&a[..], &b].concat());
            streams.extend_from_slice(&[xz(&a), xz(&b)].concat());
        }
        let got = load(&streams);
        let want = MidiFile::parse_stream(Box::new(Plain(Cursor::new(plain))), 127, &Progress::default()).unwrap();
        assert_eq!(got.track_copies, [1, 5, 5]);
        assert_eq!((got.tracks.len(), got.source_tracks), (3, 11));
        assert_eq!((got.note_count, got.file_bytes, got.end_tick), (want.note_count, want.file_bytes, want.end_tick));

        let pair = [track(30, 20), track(50, 20)].concat();
        let mut streams = xz(&[&header(7)[..], &first].concat());
        for _ in 0..3 {
            streams.extend_from_slice(&xz(&pair));
        }
        assert_eq!(load(&streams).track_copies, [1; 7]);
    }


    #[test]
    fn the_size_of_xz_layers_comes_from_their_indexes() {
        let (a, b) = (vec![7u8; 1000], vec![9u8; 70_000]);
        let two = [xz(&a), vec![0; 8], xz(&b)].concat();
        assert_eq!(xz_total(&two), Some(71_000));
        assert_eq!(xz_total(&xz(&[])), Some(0));
        assert_eq!(xz_total(b"not xz at all, not xz at all, not xz at all"), None);
    }

    /// Files of several blocks and streams, unpacked block by block: the same bytes, and damage in
    /// any block is found.
    #[test]
    fn blocks_of_an_xz_file_are_unpacked_side_by_side() {
        let dir = std::env::temp_dir().join(format!("fmp_xz_blocks_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blocks.xz");
        let data: Vec<u8> = (0..6_000_000u32).map(|i| (i * i >> 11) as u8).collect();
        let blocks = |data: &[u8]| {
            let mut o = lzma_rust2::XzOptions::with_preset(1);
            o.set_block_size(std::num::NonZeroU64::new(1_300_000));
            let mut w = lzma_rust2::XzWriter::new(Vec::new(), o).unwrap();
            w.write_all(data).unwrap();
            w.finish().unwrap()
        };
        let file = [blocks(&data[..4_000_000]), vec![0; 8], xz(&[]), blocks(&data[4_000_000..])].concat();
        std::fs::write(&path, &file).unwrap();
        let found = xz_blocks(&path).unwrap();
        assert_eq!(found.iter().map(|b| b.size).collect::<Vec<_>>(), [1_300_000, 1_300_000, 1_300_000, 100_000, 1_300_000, 700_000]);
        for at_once in [1, 2, 20] {
            let progress = Progress::default();
            let mut got = Vec::new();
            XzBlocks::new(&path, xz_blocks(&path).unwrap(), at_once, &progress).read_to_end(&mut got).unwrap();
            assert!(got == data, "{at_once} at once");
        }
        for at in [found[0].at + 30, found[3].at + found[3].len / 2, found[5].at + found[5].len - 1, found[5].stream + 7] {
            let mut bad = file.clone();
            bad[at as usize] ^= 0x20;
            std::fs::write(&path, &bad).unwrap();
            let progress = Progress::default();
            let read = XzBlocks::new(&path, xz_blocks(&path).unwrap(), 3, &progress).read_to_end(&mut Vec::new());
            assert!(read.is_err(), "damage at {at}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stream_that_comes_again_and_again_is_unpacked_twice() {
        let (a, b) = (vec![7u8; 5000], (0..90_000u32).map(|i| (i * i >> 7) as u8).collect::<Vec<_>>());
        let mut r = RepeatedXz::new(vec![xz(&a), xz(&b)], vec![(0, 3), (1, 2), (0, 1), (1, 40)], None);
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert!(got == [a.repeat(3), b.repeat(2), a.clone(), b.repeat(40)].concat());
        assert!(matches!(&r.again, Some((1, Some(kept))) if kept[..] == b[..]));
        // one that is too big to keep, and a damaged one
        let big = vec![1u8; AGAIN_MAX as usize + 1];
        let mut r = RepeatedXz::new(vec![xz(&big)], vec![(0, 3)], None);
        assert_eq!(std::io::copy(&mut r, &mut std::io::sink()).unwrap(), 3 * big.len() as u64);
        assert!(matches!(r.again, Some((0, None))));
        let mut bad = xz(&b);
        bad[200] ^= 1;
        assert!(RepeatedXz::new(vec![bad], vec![(0, 3)], None).read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn the_rest_of_a_layer_is_trusted_only_if_it_is_whole_copies() {
        let (first, t, odd) = (track(20, 50), track(30, 300), track(70, 40));
        let (x, y) = (t.len() / 3, t.len() * 2 / 3 + 1);
        let load = |streams: &[u8], verify: bool| {
            let progress = Progress::default();
            progress.verify_all.store(verify, std::sync::atomic::Ordering::Relaxed);
            let total = Some(streams.len() as u64);
            let XzScan::Repeats(r) = scan_xz_within(Cursor::new(streams.to_vec()), 0, Some(&progress), total).unwrap() else { panic!() };
            let m = MidiFile::parse_stream(Box::new(r), 127, &progress).unwrap();
            (m, progress.trusted_tracks.load(std::sync::atomic::Ordering::Relaxed))
        };
        let (mut plain, mut streams) = (header(41), xz(&[&header(41)[..], &first].concat()));
        plain.extend_from_slice(&first);
        for _ in 0..40 {
            plain.extend_from_slice(&t);
            streams.extend_from_slice(&[xz(&t[..x]), xz(&t[x..y]), xz(&t[y..])].concat());
        }
        let want = MidiFile::parse_stream(Box::new(Plain(Cursor::new(plain.clone()))), 127, &Progress::default()).unwrap();
        // whole copies to the end: the last ones are taken on trust; or all read
        let (got, trusted) = load(&streams, false);
        assert_eq!((got.track_copies.clone(), trusted), (vec![1, 40], 31));
        assert_eq!((got.note_count, got.file_bytes), (want.note_count, want.file_bytes));
        let (got, trusted) = load(&streams, true);
        assert_eq!((got.track_copies, trusted), (vec![1, 40], 0));
        // a different track at the end: not whole copies, so everything is read
        let mut streams = streams;
        streams.extend_from_slice(&xz(&odd));
        let (got, trusted) = load(&streams, false);
        assert_eq!((got.track_copies, trusted), (vec![1, 40, 1], 0));
    }

    #[test]
    fn repeated_xz_streams_are_read_once() {
        let dir = std::env::temp_dir().join(format!("fmp_xz_repeat_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let load = |name: &str| MidiFile::open_and_parse(dir.join(name), 127, &Progress::default()).unwrap();

        // A tempo-like first track, then one track repeated 40 times; and the same as a
        // plain file.
        let (first, repeated) = (track(20, 50), track(30, 300));
        let mut plain = header(41);
        plain.extend_from_slice(&first);
        for _ in 0..40 {
            plain.extend_from_slice(&repeated);
        }
        std::fs::write(dir.join("plain.mid"), &plain).unwrap();
        let mut streams = xz(&[&header(41)[..], &first].concat());
        let one = xz(&repeated);
        for _ in 0..40 {
            streams.extend_from_slice(&one);
        }
        std::fs::write(dir.join("rep.mid.xz"), &streams).unwrap();
        // nested in another layer too (that is how the real file comes)
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&streams).unwrap();
        std::fs::write(dir.join("rep.mid.xz.gz"), gz.finish().unwrap()).unwrap();

        let want = load("plain.mid");
        for name in ["rep.mid.xz", "rep.mid.xz.gz"] {
            let m = load(name);
            assert_eq!(m.track_copies, [1, 40], "{name}");
            assert_eq!((m.tracks.len(), m.source_tracks), (2, 41), "{name}");
            assert_eq!(m.note_count, want.note_count, "{name}");
            assert_eq!((m.file_bytes, m.end_tick, m.note_tracks), (want.file_bytes, want.end_tick, want.note_tracks), "{name}");
            assert_eq!(m.channels_used, want.channels_used);
            // the stored track plays the same as every copy of it in the plain file
            let notes = |m: &MidiFile, i: usize| m.track(i).records().collect::<Vec<_>>();
            assert_eq!(notes(&m, 1), notes(&want, 1), "{name}");
            assert_eq!(notes(&want, 1), notes(&want, 40));
        }

        // A repeated run of two tracks can't be counted instead of read: decoded in full.
        let pair = [track(30, 20), track(50, 20)].concat();
        let mut plain = header(7);
        plain.extend_from_slice(&first);
        let mut streams = xz(&[&header(7)[..], &first].concat());
        for _ in 0..3 {
            plain.extend_from_slice(&pair);
            streams.extend_from_slice(&xz(&pair));
        }
        std::fs::write(dir.join("plain2.mid"), &plain).unwrap();
        std::fs::write(dir.join("pairs.mid.xz"), &streams).unwrap();
        let (want, got) = (load("plain2.mid"), load("pairs.mid.xz"));
        assert_eq!(got.track_copies, [1; 7]);
        assert_eq!((got.note_count, got.file_bytes), (want.note_count, want.file_bytes));

        // An ordinary xz file, and one with different streams, load as usual.
        std::fs::write(dir.join("one.mid.xz"), xz(&plain)).unwrap();
        let mixed = [xz(&[&header(3)[..], &first].concat()), xz(&track(40, 10)), xz(&track(41, 10))].concat();
        std::fs::write(dir.join("mixed.mid.xz"), mixed).unwrap();
        assert_eq!(load("one.mid.xz").note_count, want.note_count);
        assert_eq!(load("mixed.mid.xz").track_copies, [1, 1, 1]);

        // Repeats of repeats: each stream of that file compressed alone (as the real file
        // does), so the layer above is known from the runs, without producing the copies.
        let (first, repeated) = (track(20, 50), track(30, 300));
        let mut plain = header(41);
        plain.extend_from_slice(&first);
        let (head, one) = (xz(&[&header(41)[..], &first].concat()), xz(&repeated));
        let mut inner = [&head[..]].concat();
        let mut outer = xz(&head);
        for _ in 0..40 {
            plain.extend_from_slice(&repeated);
            inner.extend_from_slice(&one);
            outer.extend_from_slice(&xz(&one));
        }
        std::fs::write(dir.join("plain3.mid"), &plain).unwrap();
        std::fs::write(dir.join("nested.mid.xz.xz"), &outer).unwrap();
        let mut scan = match scan_xz(Cursor::new(&outer), None, None).unwrap() {
            XzScan::Repeats(r) => r,
            XzScan::Plain(_) => panic!("the outer streams repeat"),
        };
        let runs = scan.xz_runs().expect("the runs decode to whole streams");
        assert_eq!(runs, [(head.clone(), 1), (one.clone(), 40)]);
        let (want, got) = (load("plain3.mid"), load("nested.mid.xz.xz"));
        assert_eq!(got.track_copies, [1, 40]);
        assert_eq!((got.note_count, got.file_bytes), (want.note_count, want.file_bytes));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
