use crate::tests::{Any, names, tree};
use crate::{Becomes, FileStamp, LiveMount, Point, Set, Step, look, own_files, take_step};
use oaktree_core::{FileMode, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_storage::{ObjectSource, Past, RawCasWireFrame, SegmentCas, SegmentCasConfig, StorageError};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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
    far.is_away.store(true, Ordering::Relaxed);
    assert_eq!(fs::read_to_string(at.join("link"))?, "mine");
    assert!(fs::read(at.join("d/large"))? == large);
    yard.stop()
}
