use crate::tests::{Any, names, tree};
use crate::{Becomes, FileStamp, LiveMount, Point, Set, Step, look, own_files, take_step};
use oaktree_core::{FileMode, RawCasWireFrame, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_storage::{ObjectSource, Past, SegmentCas, SegmentCasConfig, StorageError};
use rustix::fs::{CWD, FileType, Mode, RenameFlags, mknodat, renameat_with};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::ffi::OsStr;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt, chown, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

struct Yard {
    dir: tempfile::TempDir,
    cas: Arc<SegmentCas>,
    mount: Option<LiveMount>,
}

impl Yard {
    fn new() -> Any<Self> {
        let dir = tempfile::tempdir()?;
        let cas =
            Arc::new(SegmentCas::open(dir.path().join("cas"), SegmentCasConfig::default())?);
        for made in ["view", "at"] {
            fs::create_dir(dir.path().join(made))?;
        }
        let mut yard = Self {
            dir,
            cas,
            mount: None,
        };
        yard.start()?;
        Ok(yard)
    }

    fn start(&mut self) -> Any<()> {
        let mount = LiveMount::start(Arc::clone(&self.cas), &self.view(), &self.at(), |_, _| {})?;
        self.mount = Some(mount);
        Ok(())
    }

    fn stop(&mut self) -> Any<()> {
        if let Some(mount) = self.mount.take() {
            mount.stop()?;
        }
        Ok(())
    }

    fn view(&self) -> PathBuf {
        self.dir.path().join("view")
    }

    fn at(&self) -> PathBuf {
        self.dir.path().join("at")
    }

    fn go_to(&self, tree: ObjectId, sets: Vec<Set>) -> Any<Vec<RepoPath>> {
        let below = Some(Point { change: tree, tree });
        Ok(take_step(&self.view(), Step { below, hidden: Vec::new(), sets })?)
    }
}

const FILE: FileMode = FileMode::Regular;

#[test]
fn files_can_be_edited_and_survive_a_restart() -> Any<()> {
    let mut yard = Yard::new()?;
    let at = yard.at();
    let first = tree(
        &yard.cas,
        &[
            ("a.txt", b"first", FILE),
            ("bin/run", b"#!/bin/sh\necho ran\n", FileMode::Executable),
            ("deep/er/file", b"down here", FILE),
            ("gone/x", b"x", FILE),
            ("gone/y", b"y", FILE),
        ],
    )?;
    yard.go_to(first, Vec::new())?;
    assert_eq!(names(&at)?, ["a.txt", "bin", "deep", "gone"]);
    OpenOptions::new().append(true).open(at.join("a.txt"))?.write_all(b" and more")?;
    assert_eq!(fs::read(at.join("a.txt"))?, b"first and more");
    fs::remove_dir_all(at.join("gone"))?;
    fs::create_dir(at.join("gone"))?;
    fs::write(at.join("gone/z"), "z")?;
    assert_eq!(names(&at.join("gone"))?, ["z"]);
    fs::rename(at.join("deep/er/file"), at.join("moved"))?;
    symlink("a.txt", at.join("link"))?;
    fs::set_permissions(at.join("moved"), fs::Permissions::from_mode(0o700))?;
    assert!(fs::hard_link(at.join("a.txt"), at.join("other")).is_err());
    let ran = std::process::Command::new(at.join("bin/run")).output()?;
    assert_eq!(ran.stdout, b"ran\n");
    let refused = fs::rename(at.join("bin"), at.join("tools")).err();
    assert_eq!(refused.map(|e| e.kind()), Some(std::io::ErrorKind::CrossesDevices));

    let check = |at: &Path| -> Any<()> {
        assert_eq!(names(at)?, ["a.txt", "bin", "deep", "gone", "link", "moved"]);
        assert_eq!(fs::read(at.join("link"))?, b"first and more");
        assert_eq!(names(&at.join("gone"))?, ["z"]);
        assert_eq!(names(&at.join("deep/er"))?, Vec::<String>::new());
        assert_eq!(fs::read(at.join("moved"))?, b"down here");
        assert_eq!(fs::metadata(at.join("moved"))?.permissions().mode() & 0o777, 0o700);
        Ok(())
    };
    check(&at)?;
    let mut own = names(&own_files(&yard.view()))?;
    own.sort();
    assert_eq!(own, ["a.txt", "deep", "gone", "link", "moved"]);
    yard.stop()?;
    assert!(look(&yard.view()).is_err());
    yard.start()?;
    check(&at)?;
    yard.stop()
}

#[test]
fn an_open_file_stays_usable_after_it_is_removed_or_replaced() -> Any<()> {
    let mut yard = Yard::new()?;
    let at = yard.at();
    let first = tree(&yard.cas, &[("a", b"one", FILE), ("b", b"two", FILE)])?;
    let second = tree(&yard.cas, &[("a", b"uno", FILE), ("b", b"two", FILE)])?;
    yard.go_to(first, Vec::new())?;
    let time = fs::metadata(at.join("b"))?.modified()?;
    let mut old = fs::File::open(at.join("a"))?;
    assert_eq!(fs::read(at.join("a"))?, b"one");
    let before = fs::metadata(at.join("a"))?;
    std::thread::sleep(std::time::Duration::from_millis(5));
    yard.go_to(second, Vec::new())?;
    let mut text = String::new();
    old.read_to_string(&mut text)?;
    assert_eq!(text, "one");
    assert_eq!(fs::read(at.join("a"))?, b"uno");
    let after = fs::metadata(at.join("a"))?;
    assert!(after.ino() != before.ino() && after.modified()? > before.modified()?);
    assert_eq!(fs::metadata(at.join("b"))?.modified()?, time);

    let mut scratch =
        OpenOptions::new().read(true).write(true).create_new(true).open(at.join("scratch"))?;
    fs::remove_file(at.join("scratch"))?;
    scratch.write_all(b"still here")?;
    assert_eq!(scratch.metadata()?.len(), 10);
    scratch.seek(SeekFrom::Start(6))?;
    text.clear();
    scratch.read_to_string(&mut text)?;
    assert_eq!(text, "here");
    drop((old, scratch));
    yard.stop()
}

#[test]
fn a_step_leaves_edits_it_was_not_told_about() -> Any<()> {
    let mut yard = Yard::new()?;
    let at = yard.at();
    let path = |text: &str| RepoPath::new(text);
    let first = tree(&yard.cas, &[("a", b"1", FILE), ("b", b"1", FILE), ("d/c", b"1", FILE)])?;
    let second = tree(&yard.cas, &[("a", b"2", FILE), ("b", b"2", FILE), ("d", b"2", FILE)])?;
    yard.go_to(first, Vec::new())?;
    fs::write(at.join("a"), "mine")?;
    fs::write(at.join("b"), "2")?;
    let stamp = |name: &str| FileStamp::at(&own_files(&yard.view()).join(name));
    let time = fs::metadata(at.join("b"))?.modified()?;
    assert_eq!(names(&at.join("d"))?, ["c"]);
    let sets = vec![
        Set { path: path("a")?, becomes: Becomes::AsBelow, expected: None },
        Set { path: path("b")?, becomes: Becomes::SameBelow, expected: stamp("b") },
    ];
    assert_eq!(yard.go_to(second, sets)?, [path("a")?]);
    assert_eq!(fs::read(at.join("a"))?, b"mine");
    assert_eq!(fs::read(at.join("b"))?, b"2");
    assert_eq!(fs::metadata(at.join("b"))?.modified()?, time);
    assert_eq!(fs::read(at.join("d"))?, b"2");
    assert_eq!(names(&own_files(&yard.view()))?, ["a"]);
    yard.stop()
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }

    fn path(&mut self) -> String {
        let depth = 1 + self.roll(3);
        (0..depth).map(|_| ["a", "b", "c", "d"][self.roll(4)]).collect::<Vec<_>>().join("/")
    }
}

fn everything(at: &Path) -> Any<BTreeMap<PathBuf, String>> {
    let mut found = BTreeMap::new();
    let mut waiting = vec![at.to_path_buf()];
    while let Some(directory) = waiting.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            let meta = fs::symlink_metadata(&path)?;
            let what = if meta.is_dir() {
                waiting.push(path.clone());
                "directory".to_string()
            } else if meta.is_symlink() {
                format!("to {}", fs::read_link(&path)?.display())
            } else {
                let bytes = fs::read(&path)?;
                assert_eq!(bytes.len() as u64, meta.len(), "{}", path.display());
                let mode = meta.permissions().mode() & 0o111 != 0;
                format!("{mode} {}", String::from_utf8_lossy(&bytes))
            };
            found.insert(path.strip_prefix(at)?.to_path_buf(), what);
        }
    }
    Ok(found)
}

fn act(at: &Path, plan: &[String; 2], what: usize, size: usize) -> bool {
    let [one, other] = plan.each_ref().map(|path| at.join(path));
    match what {
        0..=2 => fs::write(&one, "x".repeat(size)).is_ok(),
        3 => OpenOptions::new().append(true).open(&one).and_then(|mut f| f.write_all(b"+")).is_ok(),
        4 => fs::create_dir(&one).is_ok(),
        5 => fs::remove_file(&one).is_ok(),
        6 => fs::remove_dir(&one).is_ok(),
        7 => fs::remove_dir_all(&one).is_ok(),
        8 if !one.is_dir() || one.is_symlink() => fs::rename(&one, &other).is_ok(),
        9 => symlink("a", &one).is_ok(),
        10 => OpenOptions::new().write(true).open(&one).and_then(|f| f.set_len(3)).is_ok(),
        11 if one.is_file() && !one.is_symlink() => {
            fs::set_permissions(&one, fs::Permissions::from_mode(0o755)).is_ok()
        }
        _ => false,
    }
}

#[test]
fn it_behaves_like_an_ordinary_folder() -> Any<()> {
    for seed in 1..=6_u64 {
        let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut yard = Yard::new()?;
        let (at, plain) = (yard.at(), yard.dir.path().join("plain"));
        fs::create_dir(&plain)?;
        let mut files: BTreeMap<String, String> = BTreeMap::new();
        for _ in 0..12 {
            let path = dice.path();
            let clashes = files.keys().any(|held| {
                held.starts_with(&format!("{path}/")) || path.starts_with(&format!("{held}/"))
            });
            if !clashes {
                files.insert(path.clone(), format!("from below {path}"));
            }
        }
        let below: Vec<(&str, &[u8], FileMode)> =
            files.iter().map(|(path, text)| (path.as_str(), text.as_bytes(), FILE)).collect();
        for (path, text) in &files {
            let place = plain.join(path);
            fs::create_dir_all(place.parent().ok_or("no parent")?)?;
            fs::write(place, text)?;
        }
        yard.go_to(tree(&yard.cas, &below)?, Vec::new())?;
        let mut worked = BTreeSet::new();
        for round in 0..400 {
            let plan = [dice.path(), dice.path()];
            let (what, size) = (dice.roll(12), dice.roll(40));
            let there = act(&plain, &plan, what, size);
            let here = act(&at, &plan, what, size);
            assert_eq!(here, there, "seed {seed}, round {round}, action {what} on {plan:?}");
            if here {
                worked.insert(what);
            }
            if round % 20 == 0 {
                assert_eq!(everything(&at)?, everything(&plain)?, "seed {seed}, round {round}");
            }
            if round == 200 {
                yard.stop()?;
                yard.start()?;
            }
        }
        assert_eq!(everything(&at)?, everything(&plain)?, "seed {seed}");
        assert!(worked.len() >= 9, "{worked:?}");
        yard.stop()?;
    }
    Ok(())
}

struct Far {
    cas: SegmentCas,
    asked: AtomicUsize,
    sent: AtomicUsize,
    is_away: AtomicBool,
}

impl ObjectSource for Far {
    fn fetch(
        &self,
        wanted: &[ObjectId],
        keep: &mut dyn FnMut(&[RawCasWireFrame]) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        if self.is_away.load(Ordering::Relaxed) {
            return Err(StorageError::Unavailable("no line".to_string()));
        }
        self.sent.fetch_add(wanted.len(), Ordering::Relaxed);
        let frames: Result<Vec<_>, _> = wanted.iter().map(|id| self.cas.get_raw_wire_frame(id)).collect();
        keep(&frames?)
    }

    fn past(&self, _: &ObjectId, _: usize) -> Result<Option<Past>, StorageError> {
        Ok(None)
    }
}

impl Far {
    fn beside(yard: &Yard) -> Any<Arc<Self>> {
        let far = Arc::new(Self {
            cas: SegmentCas::open(yard.dir.path().join("far"), SegmentCasConfig::default())?,
            asked: AtomicUsize::new(0),
            sent: AtomicUsize::new(0),
            is_away: AtomicBool::new(false),
        });
        yard.cas.upstream().install(Arc::clone(&far) as Arc<dyn ObjectSource>);
        Ok(far)
    }

    fn count(&self, work: impl FnOnce() -> Any<()>) -> Any<(usize, usize)> {
        let (asked, sent) = (self.asked.load(Ordering::Relaxed), self.sent.load(Ordering::Relaxed));
        work()?;
        let now = (self.asked.load(Ordering::Relaxed), self.sent.load(Ordering::Relaxed));
        Ok((now.0 - asked, now.1 - sent))
    }
}

#[test]
fn many_files_of_a_folder_are_fetched_together_and_one_alone() -> Any<()> {
    let mut yard = Yard::new()?;
    let far = Far::beside(&yard)?;
    let at = yard.at();
    let large = vec![7; 900_000];
    let mut files: Vec<(String, Vec<u8>)> =
        (0..600).map(|n| (format!("many/f{n:03}"), format!("{n}").into_bytes())).collect();
    files.extend((0..60).map(|n| (format!("wide/d{n}/in/f"), b"x".to_vec())));
    files.push(("many/f300-large".to_string(), large.clone()));
    let files: Vec<(&str, &[u8], FileMode)> =
        files.iter().map(|(name, text)| (name.as_str(), text.as_slice(), FILE)).collect();
    yard.go_to(tree(&far.cas, &files)?, Vec::new())?;

    let read = |n: usize| -> Any<()> {
        assert_eq!(fs::read_to_string(at.join(format!("many/f{n:03}")))?, n.to_string());
        Ok(())
    };
    let (_, sent) = far.count(|| read(5))?;
    assert!(sent <= 4, "{sent} objects were sent for one small file");
    let (asked, sent) = far.count(|| (0..600).try_for_each(read))?;
    assert!(asked < 30 && sent <= 1200, "{asked} requests and {sent} objects for 600 files");
    let (_, sent) = far.count(|| {
        assert_eq!(fs::read(at.join("many/f300-large"))?, large);
        Ok(())
    })?;
    assert!(sent > 1, "a large file was fetched before anyone read it");
    let (asked, _) = far.count(|| {
        for name in names(&at.join("wide"))? {
            assert_eq!(names(&at.join("wide").join(name))?, ["in"]);
        }
        Ok(())
    })?;
    assert!(asked <= 3, "{asked} requests to look into 60 folders");
    yard.stop()
}

#[test]
fn what_you_wrote_is_there_without_a_line_after_it_landed() -> Any<()> {
    let mut yard = Yard::new()?;
    let far = Far::beside(&yard)?;
    let at = yard.at();
    let large: Vec<u8> = (0..9_000_000_u32).map(|n| (n % 251) as u8).collect();
    let files: [(&str, &[u8], FileMode); 3] =
        [("a", b"mine", FILE), ("d/large", &large, FILE), ("link", b"a", FileMode::Symlink)];
    yard.go_to(tree(&far.cas, &[("before", b"1", FILE)])?, Vec::new())?;
    fs::write(at.join("a"), "mine")?;
    fs::create_dir(at.join("d"))?;
    fs::write(at.join("d/large"), &large)?;
    symlink("a", at.join("link"))?;
    let long_ago = UNIX_EPOCH - Duration::from_secs(86_400);
    OpenOptions::new().write(true).open(at.join("a"))?.set_modified(long_ago)?;
    let landed = tree(&far.cas, &files)?;
    let mut sets = Vec::new();
    for (name, ..) in files {
        let expected = FileStamp::at(&own_files(&yard.view()).join(name));
        sets.push(Set { path: RepoPath::new(name)?, becomes: Becomes::SameBelow, expected });
    }
    assert_eq!(yard.go_to(landed, sets)?, []);
    assert_eq!(names(&own_files(&yard.view()))?, [""; 0]);
    assert_eq!(names(&at)?, ["a", "d", "link"]);
    assert_eq!(names(&at.join("d"))?, ["large"]);
    assert_eq!(fs::metadata(at.join("a"))?.modified()?, long_ago);
    far.is_away.store(true, Ordering::Relaxed);
    assert_eq!(fs::read_to_string(at.join("link"))?, "mine");
    assert!(fs::read(at.join("d/large"))? == large);
    yard.stop()
}

#[test]
fn a_file_open_for_reading_shows_what_others_write_to_it() -> Any<()> {
    let mut yard = Yard::new()?;
    let at = yard.at();
    let files: [(&str, &[u8], FileMode); 4] = [
        ("log", b"one\n", FILE),
        ("cut", b"a long line", FILE),
        ("kept", b"a line", FILE),
        ("moved", b"old", FILE),
    ];
    yard.go_to(tree(&yard.cas, &files)?, Vec::new())?;
    let mut open = files
        .iter()
        .map(|(name, ..)| fs::File::open(at.join(name)))
        .collect::<io::Result<Vec<_>>>()?;
    let mut text = String::new();
    open[0].read_to_string(&mut text)?;
    assert_eq!(text, "one\n");
    OpenOptions::new().append(true).open(at.join("log"))?.write_all(b"two\n")?;
    open[0].read_to_string(&mut text)?;
    assert_eq!(text, "one\ntwo\n");
    fs::write(at.join("cut"), "short")?;
    OpenOptions::new().write(true).open(at.join("kept"))?.set_len(4)?;
    fs::rename(at.join("moved"), at.join("here"))?;
    OpenOptions::new().write(true).open(at.join("here"))?.write_all(b"new")?;
    fs::remove_file(at.join("kept"))?;
    for (file, wanted) in open[1..].iter_mut().zip(["short", "a li", "new"]) {
        text.clear();
        file.read_to_string(&mut text)?;
        assert_eq!((text.as_str(), file.metadata()?.len()), (wanted, wanted.len() as u64));
    }
    drop(open);
    yard.stop()
}

type Deed = fn(&Path) -> io::Result<String>;

fn done(result: io::Result<()>) -> io::Result<String> {
    result.map(|()| String::new())
}

fn mode(path: &Path, bits: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(bits))
}

fn append(path: &Path) -> io::Result<()> {
    OpenOptions::new().append(true).open(path)?.write_all(b" and more")
}

const DEEDS: &[(&str, Deed)] = &[
    ("move only to a free name", |at| {
        let taken = renameat_with(CWD, at.join("a"), CWD, at.join("b"), RenameFlags::NOREPLACE);
        let free = renameat_with(CWD, at.join("a"), CWD, at.join("free"), RenameFlags::NOREPLACE);
        Ok(format!("{taken:?} {free:?}"))
    }),
    ("move a file onto a folder", |at| done(fs::rename(at.join("b"), at.join("d")))),
    ("move a folder onto a file", |at| {
        fs::create_dir(at.join("own"))?;
        done(fs::rename(at.join("own"), at.join("b")))
    }),
    ("move a folder onto a full one", |at| done(fs::rename(at.join("own"), at.join("d")))),
    ("move a folder onto an empty one", |at| {
        fs::write(at.join("own/inside"), "inside")?;
        fs::remove_file(at.join("e/only"))?;
        done(fs::rename(at.join("own"), at.join("e")))
    }),
    ("move a folder into itself", |at| {
        fs::create_dir(at.join("e/deeper"))?;
        done(fs::rename(at.join("e"), at.join("e/deeper/e")))
    }),
    ("remove a full folder", |at| done(fs::remove_dir(at.join("d")))),
    ("remove a file as a folder", |at| done(fs::remove_dir(at.join("b")))),
    ("remove a folder as a file", |at| done(fs::remove_file(at.join("d")))),
    ("remove what is not there", |at| done(fs::remove_file(at.join("nothing")))),
    ("make a folder that is there", |at| done(fs::create_dir(at.join("d")))),
    ("make a file that is there", |at| {
        OpenOptions::new().write(true).create_new(true).open(at.join("b")).map(|_| String::new())
    }),
    ("look for something inside a file", |at| fs::read_to_string(at.join("b/inside"))),
    ("write into a folder that is not there", |at| done(fs::write(at.join("no/file"), "x"))),
    ("follow a file as a link", |at| fs::read_link(at.join("b")).map(|to| to.display().to_string())),
    ("follow a link", |at| fs::read_link(at.join("link")).map(|to| to.display().to_string())),
    ("write through a link", |at| {
        append(&at.join("link"))?;
        fs::read_to_string(at.join("b"))
    }),
    ("use the longest name", |at| done(fs::write(at.join("n".repeat(255)), "long"))),
    ("use too long a name", |at| done(fs::write(at.join("n".repeat(256)), "too long"))),
    ("use a name that is not text", |at| {
        let place = at.join(OsStr::from_bytes(b"\xff\xfe"));
        fs::write(&place, "odd")?;
        append(&place)?;
        fs::rename(&place, at.join("even"))?;
        fs::read_to_string(at.join("even"))
    }),
    ("write to a file that may only be read", |at| {
        mode(&at.join("read"), 0o400)?;
        assert_eq!(fs::read(at.join("read"))?, b"read");
        done(append(&at.join("read")))
    }),
    ("write to a file that may not be read", |at| {
        mode(&at.join("write"), 0o200)?;
        append(&at.join("write"))?;
        fs::read_to_string(at.join("write"))
    }),
    ("read it once that is allowed", |at| {
        mode(&at.join("write"), 0o600)?;
        fs::read_to_string(at.join("write"))
    }),
    ("make and remove in a folder that may only be read", |at| {
        mode(&at.join("kept"), 0o555)?;
        let made = fs::write(at.join("kept/new"), "new").map_err(|error| error.kind());
        let gone = fs::remove_file(at.join("kept/file")).map_err(|error| error.kind());
        mode(&at.join("kept"), 0o755)?;
        Ok(format!("{made:?} {gone:?}"))
    }),
    ("give a file away", |at| done(chown(at.join("b"), Some(0), None))),
    ("give a file to yourself", |at| {
        let meta = fs::metadata(at.join("b"))?;
        done(chown(at.join("b"), Some(meta.uid()), Some(meta.gid())))
    }),
    ("change an open file that has no name", |at| {
        let file = OpenOptions::new().read(true).write(true).open(at.join("gone"))?;
        fs::remove_file(at.join("gone"))?;
        file.set_len(2)?;
        file.set_len(6)?;
        file.write_all_at(b"!", 8)?;
        file.set_permissions(fs::Permissions::from_mode(0o640))?;
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))?;
        let (meta, mut bytes) = (file.metadata()?, Vec::new());
        (&file).read_to_end(&mut bytes)?;
        let changed = meta.modified()?;
        Ok(format!("{bytes:?} {} {:o} {changed:?}", meta.len(), meta.mode()))
    }),
    ("set the time of a file", |at| {
        let mut seen = String::new();
        for time in [UNIX_EPOCH + Duration::new(981_173_106, 5000), UNIX_EPOCH - Duration::from_secs(86_400)] {
            OpenOptions::new().write(true).open(at.join("timed"))?.set_modified(time)?;
            seen.push_str(&format!("{:?} ", fs::metadata(at.join("timed"))?.modified()?));
        }
        Ok(seen)
    }),
];

#[test]
fn it_refuses_and_allows_what_an_ordinary_folder_does() -> Any<()> {
    let mut yard = Yard::new()?;
    let (at, plain) = (yard.at(), yard.dir.path().join("plain"));
    let names = [
        "a", "b", "d/file", "e/only", "gone", "kept/file", "read", "timed", "write",
    ];
    let mut files: Vec<(&str, &[u8], FileMode)> = names
        .iter()
        .map(|name| (*name, name.rsplit('/').next().unwrap_or_default().as_bytes(), FILE))
        .collect();
    files.push(("link", b"b", FileMode::Symlink));
    let below = tree(&yard.cas, &files)?;
    crate::write_tree(&yard.cas, &below, &[], &plain)?;
    yard.go_to(below, Vec::new())?;
    let mut wrong = Vec::new();
    for (what, deed) in DEEDS {
        let [here, there] = [&at, &plain].map(|root| deed(root).map_err(|error| error.raw_os_error()));
        if here != there {
            wrong.push(format!("{what}: {here:?} instead of {there:?}"));
        }
    }
    assert_eq!(wrong, [""; 0]);
    assert_eq!(everything(&at)?, everything(&plain)?);
    yard.stop()
}

#[test]
fn what_it_cannot_do_it_refuses_and_leaves_everything_as_it_was() -> Any<()> {
    let mut yard = Yard::new()?;
    let at = yard.at();
    let files: [(&str, &[u8], FileMode); 3] = [("a", b"1", FILE), ("b", b"2", FILE), ("d/c", b"3", FILE)];
    yard.go_to(tree(&yard.cas, &files)?, Vec::new())?;
    let before = everything(&at)?;
    let refused = |result: rustix::io::Result<()>| result.map_err(io::Error::from).map_err(|e| e.kind());
    let swapped = renameat_with(CWD, at.join("a"), CWD, at.join("b"), RenameFlags::EXCHANGE);
    assert_eq!(refused(swapped), Err(ErrorKind::InvalidInput));
    let pipe = mknodat(CWD, at.join("pipe"), FileType::Fifo, Mode::from_raw_mode(0o600), 0);
    assert_eq!(refused(pipe), Err(ErrorKind::PermissionDenied));
    assert_eq!(everything(&at)?, before);
    assert_eq!(names(&own_files(&yard.view()))?, [""; 0]);
    yard.stop()
}

#[test]
fn a_file_that_cannot_be_fetched_is_never_shown_empty_or_changed_in_part() -> Any<()> {
    let mut yard = Yard::new()?;
    let far = Far::beside(&yard)?;
    let at = yard.at();
    let files: [(&str, &[u8], FileMode); 4] =
        [("a", b"first", FILE), ("b", b"second", FILE), ("c", b"third", FILE), ("link", b"a", FileMode::Symlink)];
    yard.go_to(tree(&far.cas, &files)?, Vec::new())?;
    far.is_away.store(true, Ordering::Relaxed);
    let refused = |result: io::Result<()>| result.map_err(|error| error.raw_os_error());
    let unreadable = Err(Some(rustix::io::Errno::IO.raw_os_error()));
    assert_eq!(refused(fs::read(at.join("a")).map(drop)), unreadable);
    assert_eq!(refused(append(&at.join("a"))), unreadable);
    assert_eq!(refused(fs::rename(at.join("a"), at.join("z"))), unreadable);
    assert_eq!(refused(mode(&at.join("a"), 0o755)), unreadable);
    assert_eq!(refused(OpenOptions::new().write(true).open(at.join("a")).and_then(|f| f.set_len(2))), unreadable);
    assert_eq!(refused(fs::read_link(at.join("link")).map(drop)), unreadable);
    assert_eq!(names(&at)?, ["a", "b", "c", "link"]);
    assert_eq!(names(&own_files(&yard.view()))?, [""; 0]);
    fs::write(at.join("b"), "replaced")?;
    fs::remove_file(at.join("c"))?;
    far.is_away.store(false, Ordering::Relaxed);
    append(&at.join("a"))?;
    assert_eq!(fs::read_to_string(at.join("link"))?, "first and more");
    assert_eq!(fs::read_to_string(at.join("b"))?, "replaced");
    assert_eq!(names(&at)?, ["a", "b", "link"]);
    yard.stop()
}
