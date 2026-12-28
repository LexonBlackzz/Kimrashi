//! What plays after what: the songs that were opened together, and the MIDIs of a folder. Plain rules; the
//! interface drives them (`AppState::play_song`) and draws them (`queue_ui`).

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

#[derive(Clone, Debug)]
pub struct Song {
    /// Given by the queue, and never again to another song.
    pub id: u64,
    pub path: PathBuf,
    /// The file inside an archive that was picked.
    pub entry: Option<String>,
    pub size: u64,
    /// Notes and microseconds, known once it has been loaded.
    pub facts: Option<(u64, u64)>,
    /// It couldn't be opened.
    pub broken: bool,
}

impl Song {
    pub fn new(path: PathBuf, entry: Option<String>) -> Self {
        let size = std::fs::metadata(&path).map_or(0, |m| m.len());
        Self { id: 0, path, entry, size, facts: None, broken: false }
    }

    pub fn name(&self) -> String {
        let name = file_name(&self.path);
        match &self.entry { Some(e) => format!("{name} › {e}"), None => name }
    }
}

fn file_name(path: &Path) -> String { path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned() }

#[derive(Default)]
pub struct Queue {
    songs: Vec<Song>,
    /// The playing song or, while none of them plays, the one to go on with.
    at: usize,
    playing: bool,
    last_id: u64,
}

impl Queue {
    pub fn songs(&self) -> &[Song] { &self.songs }
    pub fn get(&self, id: u64) -> Option<&Song> { self.songs.iter().find(|s| s.id == id) }
    fn index(&self, id: u64) -> Option<usize> { self.songs.iter().position(|s| s.id == id) }

    /// The place of the playing song.
    pub fn current(&self) -> Option<usize> { self.playing.then_some(self.at) }

    pub fn replace(&mut self, songs: Vec<Song>) {
        self.songs.clear();
        (self.at, self.playing) = (0, false);
        self.add(songs);
    }

    /// Returns the first one's id.
    pub fn add(&mut self, songs: Vec<Song>) -> Option<u64> {
        let first = self.songs.len();
        for mut s in songs {
            self.last_id += 1;
            s.id = self.last_id;
            self.songs.push(s);
        }
        self.songs.get(first).map(|s| s.id)
    }

    fn from(&self, i: usize) -> Option<u64> { self.songs.iter().skip(i).find(|s| !s.broken).map(|s| s.id) }
    fn up_to(&self, i: usize) -> Option<u64> { self.songs[..i].iter().rfind(|s| !s.broken).map(|s| s.id) }

    pub fn next(&self) -> Option<u64> { self.from(self.at + self.playing as usize) }
    pub fn previous(&self) -> Option<u64> { self.up_to(self.at) }

    /// Like `next` and `previous`, but of this song.
    pub fn after(&self, id: u64) -> Option<u64> { self.from(self.index(id)? + 1) }
    pub fn before(&self, id: u64) -> Option<u64> { self.up_to(self.index(id)?) }

    /// If none of them plays, go on with this one.
    pub fn aim(&mut self, id: u64) {
        if let Some(i) = self.index(id).filter(|_| !self.playing) { self.at = i; }
    }

    /// This one plays now (it may have been removed meanwhile: then none of them does).
    pub fn started(&mut self, id: u64) {
        match self.index(id) {
            Some(i) => {
                (self.at, self.playing) = (i, true);
                self.songs[i].broken = false;
            }
            None => self.ended(),
        }
    }

    pub fn learn(&mut self, id: u64, notes: u64, us: u64) {
        if let Some(i) = self.index(id) { self.songs[i].facts = Some((notes, us)); }
    }

    pub fn failed(&mut self, id: u64) {
        if let Some(i) = self.index(id) { self.songs[i].broken = true; }
    }

    /// The playing song is over: go on after it.
    pub fn ended(&mut self) { self.at += std::mem::take(&mut self.playing) as usize; }

    /// The playing song was closed: go on with it.
    pub fn unloaded(&mut self) { self.playing = false; }

    pub fn remove(&mut self, id: u64) {
        let Some(i) = self.index(id) else { return };
        self.songs.remove(i);
        if i < self.at { self.at -= 1; } else if i == self.at { self.playing = false; }
    }

    /// `to`: its place afterwards.
    pub fn move_to(&mut self, id: u64, to: usize) {
        let Some(i) = self.index(id) else { return };
        let stays = self.songs.get(self.at).map(|s| s.id);
        let song = self.songs.remove(i);
        self.songs.insert(to.min(self.songs.len()), song);
        self.at = stays.and_then(|id| self.index(id)).unwrap_or(self.songs.len());
    }

    /// Removes all but the playing song.
    pub fn clear(&mut self) {
        let playing = self.current().map(|i| self.songs.swap_remove(i));
        self.songs = Vec::from_iter(playing);
        self.at = 0;
    }
}

/// The order people expect of names: numbers by value, capitals like small letters.
pub fn natural(a: &str, b: &str) -> Ordering {
    let small = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<Vec<_>>();
    let (x, y) = (small(a), small(b));
    let (mut i, mut j) = (0, 0);
    // The digits at `at`, without zeros in front, and where they end.
    let number = |s: &[char], at: usize| {
        let end = s[at..].iter().position(|c| !c.is_ascii_digit()).map_or(s.len(), |n| at + n);
        let from = s[at..end].iter().position(|&c| c != '0').map_or(end, |n| at + n);
        (from, end)
    };
    while i < x.len() && j < y.len() {
        let order = if x[i].is_ascii_digit() && y[j].is_ascii_digit() {
            let ((from, end), (from2, end2)) = (number(&x, i), number(&y, j));
            (i, j) = (end, end2);
            (end - from).cmp(&(end2 - from2)).then_with(|| x[from..end].cmp(&y[from2..end2]))
        } else {
            (i, j) = (i + 1, j + 1);
            x[i - 1].cmp(&y[j - 1])
        };
        if order.is_ne() { return order; }
    }
    (x.len() - i).cmp(&(y.len() - j)).then_with(|| a.cmp(b))
}

/// The songs at `paths`, by name; a folder's stand in its place, by their path in it. Nothing if `stop` is set meanwhile.
pub fn collect(mut paths: Vec<PathBuf>, stop: &AtomicBool) -> Vec<Song> {
    paths.sort_by(|a, b| natural(&file_name(a), &file_name(b)));
    let mut out = Vec::new();
    for path in paths {
        if !path.is_dir() { out.push(path); continue; }
        let (mut folders, mut files) = (vec![path.clone()], Vec::new());
        while let Some(folder) = folders.pop() {
            for e in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                if stop.load(Relaxed) { return Vec::new(); }
                // (a link is neither: folders can link in circles)
                let Ok(kind) = e.file_type() else { continue };
                if kind.is_dir() { folders.push(e.path()); } else if is_song(&e.file_name().to_string_lossy()) { files.push(e.path()); }
            }
        }
        let inside = |p: &PathBuf| p.strip_prefix(&path).unwrap_or(p).to_string_lossy().replace('\\', "/");
        let mut files: Vec<_> = files.into_iter().map(|p| (inside(&p), p)).collect();
        files.sort_by(|a, b| natural(&a.0, &b.0));
        out.extend(files.into_iter().map(|f| f.1));
    }
    if stop.load(Relaxed) { return Vec::new(); }
    out.into_iter().map(|p| Song::new(p, None)).collect()
}

/// Whether a file found in a folder is one to play. Of a RAR in several parts only the first is.
fn is_song(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let later_part = name.strip_suffix(".rar").and_then(|n| n.rsplit_once(".part")).and_then(|(_, n)| n.parse::<u32>().ok()).is_some_and(|n| n > 1);
    !later_part && name.rsplit_once('.').is_some_and(|(_, end)| crate::archive::EXTENSIONS.contains(&end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// `n` songs, "0.mid", "1.mid" and so on, and their ids.
    fn q(n: usize) -> (Queue, Vec<u64>) {
        let mut q = Queue::default();
        q.replace((0..n).map(|k| Song::new(format!("{k}.mid").into(), None)).collect());
        let ids = q.songs().iter().map(|s| s.id).collect();
        (q, ids)
    }

    fn names(q: &Queue) -> Vec<String> { q.songs().iter().map(Song::name).collect() }

    #[test]
    fn songs_follow_each_other_to_the_end() {
        let (mut q, id) = q(3);
        assert_eq!((q.current(), q.next()), (None, Some(id[0])));
        for k in 0..3 {
            q.started(id[k]);
            assert_eq!((q.current(), q.next()), (Some(k), id.get(k + 1).copied()));
            q.ended();
            assert_eq!((q.current(), q.next()), (None, id.get(k + 1).copied()));
        }
    }

    #[test]
    fn after_removing_the_playing_song_its_follower_is_next() {
        let (mut q, id) = q(3);
        q.started(id[1]);
        q.remove(id[1]);
        assert_eq!((q.current(), q.next(), q.previous()), (None, Some(id[2]), Some(id[0])));
    }

    #[test]
    fn removing_a_song_before_the_playing_one_keeps_it() {
        let (mut q, id) = q(3);
        q.started(id[1]);
        q.remove(id[0]);
        assert_eq!((q.current(), q.next(), q.previous()), (Some(0), Some(id[2]), None));
    }

    #[test]
    fn moving_keeps_the_playing_song() {
        let (mut q, id) = q(3);
        q.started(id[1]);
        q.move_to(id[0], 2);
        assert_eq!((names(&q), q.current(), q.next()), (vec!["1.mid".into(), "2.mid".into(), "0.mid".into()], Some(0), Some(id[2])));
        q.move_to(id[1], 2);
        assert_eq!((q.current(), q.next(), q.previous()), (Some(2), None, Some(id[0])));
        q.move_to(id[1], 99);
        assert_eq!(q.current(), Some(2));
    }

    #[test]
    fn a_song_moved_or_removed_while_it_loads() {
        let (mut q, id) = q(3);
        q.aim(id[2]);
        q.move_to(id[2], 0);
        q.started(id[2]);
        assert_eq!((q.current(), q.next()), (Some(0), Some(id[0])));
        let (mut q, id) = self::q(3);
        q.aim(id[2]);
        q.remove(id[2]);
        q.started(id[2]);
        q.learn(id[2], 1, 1);
        q.failed(id[2]);
        assert_eq!((q.current(), q.songs().len()), (None, 2));
    }

    /// While another song plays on, one that is loading and was removed takes its place without being in the list.
    #[test]
    fn a_removed_song_that_starts_ends_the_one_before() {
        let (mut q, id) = q(3);
        q.started(id[0]);
        q.remove(id[2]);
        q.started(id[2]);
        assert_eq!((q.current(), q.next()), (None, Some(id[1])));
    }

    #[test]
    fn broken_songs_are_passed_over() {
        let (mut q, id) = q(3);
        q.started(id[0]);
        q.failed(id[1]);
        assert_eq!(q.next(), Some(id[2]));
        q.started(id[2]);
        assert_eq!(q.previous(), Some(id[0]));
        q.started(id[1]);
        assert!(!q.songs()[1].broken);
    }

    #[test]
    fn neighbours_of_any_song() {
        let (mut q, id) = q(4);
        q.failed(id[1]);
        assert_eq!((q.after(id[0]), q.after(id[3]), q.before(id[2]), q.before(id[0]), q.after(99)), (Some(id[2]), None, Some(id[0]), None, None));
    }

    #[test]
    fn a_queue_of_broken_songs_stops() {
        let (mut q, _) = q(4);
        let mut rounds = 0;
        while let Some(id) = q.next() { q.aim(id); q.failed(id); rounds += 1; assert!(rounds < 10); }
        assert_eq!(rounds, 4);
    }

    #[test]
    fn unloading_stays_ended_moves_on() {
        let (mut q, id) = q(3);
        q.started(id[1]);
        q.unloaded();
        assert_eq!((q.current(), q.next()), (None, Some(id[1])));
        q.started(id[1]);
        q.ended();
        assert_eq!((q.current(), q.next()), (None, Some(id[2])));
    }

    #[test]
    fn clear_keeps_what_plays() {
        let (mut q, id) = q(3);
        q.started(id[1]);
        q.clear();
        assert_eq!((names(&q), q.current(), q.next()), (vec!["1.mid".into()], Some(0), None));
        q.unloaded();
        q.clear();
        assert_eq!((q.songs().len(), q.next(), q.previous()), (0, None, None));
    }

    #[test]
    fn adding_goes_to_the_end_and_replacing_starts_over() {
        let (mut q, id) = q(2);
        q.started(id[1]);
        let new = q.add(vec![Song::new("new.mid".into(), None), Song::new("newer.mid".into(), None)]).unwrap();
        assert!(!id.contains(&new));
        assert_eq!((q.current(), q.next(), q.songs().len()), (Some(1), Some(new), 4));
        assert_eq!(q.add(vec![]), None);
        q.replace(vec![Song::new("a.mid".into(), None)]);
        assert_eq!((q.current(), q.songs().len(), q.next()), (None, 1, Some(q.songs()[0].id)));
        assert!(!id.contains(&q.songs()[0].id) && q.songs()[0].id != new, "ids are never used again");
    }

    #[test]
    fn a_song_knows_its_name_and_what_was_learned() {
        let (mut q, id) = q(1);
        q.learn(id[0], 5, 7);
        assert_eq!((q.get(id[0]).unwrap().facts, q.get(99).is_none()), (Some((5, 7)), true));
        assert_eq!(Song::new("x/songs.zip".into(), Some("in/two.mid".into())).name(), "songs.zip › in/two.mid");
    }

    #[test]
    fn names_sort_as_people_count() {
        let mut v = ["b 10.mid", "B 2.mid", "a.mid", "b 02 x.mid", "b 99999999999999999999999.mid", "東方.mid"];
        v.sort_by(|a, b| natural(a, b));
        assert_eq!(v, ["a.mid", "b 02 x.mid", "B 2.mid", "b 10.mid", "b 99999999999999999999999.mid", "東方.mid"]);
        for (a, b) in [("a1", "a01"), ("A", "a"), ("a", "ab"), ("1", "a"), ("0", "00")] {
            assert!(natural(a, b).is_ne() && natural(a, b) == natural(b, a).reverse(), "{a} {b}");
        }
    }

    #[test]
    fn a_folder_gives_its_songs() {
        let dir = std::env::temp_dir().join(format!("kimrashi_queue_test_{}", std::process::id()));
        for d in ["sub", "e"] { std::fs::create_dir_all(dir.join(d)).unwrap(); }
        for f in ["10.mid", "2.mid", "notes.txt", "sub/1.MID", "set.part1.rar", "set.part2.rar", "set.part03.rar"] { std::fs::write(dir.join(f), b"1234").unwrap(); }
        let go = AtomicBool::new(false);
        let found = |paths: Vec<PathBuf>, stop: &AtomicBool| collect(paths, stop).into_iter()
            .map(|s| s.path.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/")).collect::<Vec<_>>();
        assert_eq!(found(vec![dir.clone()], &go), ["2.mid", "10.mid", "set.part1.rar", "sub/1.MID"]);
        assert_eq!(found(vec![dir.join("notes.txt"), dir.join("10.mid"), dir.join("2.mid")], &go), ["2.mid", "10.mid", "notes.txt"]);
        assert_eq!(found(vec![dir.join("sub"), dir.join("2.mid")], &go), ["2.mid", "sub/1.MID"]);
        assert_eq!(collect(vec![dir.join("2.mid")], &go)[0].size, 4);
        assert!(found(vec![dir.clone()], &AtomicBool::new(true)).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
