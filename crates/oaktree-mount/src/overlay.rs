use crate::stamp::FileStamp;
use dashmap::DashMap;
use oaktree_core::{FileMode, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::{
    DirEntry, DirectoryNode, FileEntry, TreeManifestEngine, TreeStager, View,
};
use oaktree_storage::{SegmentCas, StorageError, sync_dirs, write_file_atomic};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, FileTimes, Metadata, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::ops::Bound;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const STATE: &str = "state.json";
const LOG: &str = "gone.log";
const OWN: &str = "own";
const DRAFTS: &str = "drafts";
const MOST_LISTINGS: usize = 4096;
const MOST_TIMES: usize = 100_000;
const FETCHED_ALONE: usize = 3;
const MOST_TOGETHER: usize = 256;
const LARGEST_AHEAD: u64 = 256 << 10;
const BYTES_AHEAD: u64 = 16 << 20;
const KEPT_AT_ONCE: u64 = 8 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub change: ObjectId,
    pub tree: ObjectId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Becomes {
    Moved(PathBuf),
    AsBelow,
    SameBelow,
    Nothing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Set {
    pub path: RepoPath,
    pub becomes: Becomes,
    pub expected: Option<FileStamp>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub below: Option<Point>,
    pub hidden: Vec<RepoPath>,
    pub sets: Vec<Set>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Held {
    generation: u64,
    pub below: Option<Point>,
    pub hidden: Vec<RepoPath>,
    since_ns: i64,
    times: BTreeMap<RepoPath, i64>,
    pub gone: BTreeSet<RepoPath>,
}

#[derive(Serialize, Deserialize)]
struct Logged {
    generation: u64,
    gone: RepoPath,
}

pub(crate) struct State {
    pub held: Held,
    log: File,
    is_log_whole: bool,
}

impl State {
    fn logged<T>(&mut self, done: io::Result<T>) -> io::Result<T> {
        self.is_log_whole &= done.is_ok();
        done
    }
}

pub(crate) enum Found {
    Own(Metadata),
    Below(DirEntry),
}

#[derive(Default)]
struct Reading {
    folder: PathBuf,
    fetched: usize,
}

pub(crate) struct Overlay {
    pub cas: Arc<SegmentCas>,
    dir: PathBuf,
    listings: DashMap<ObjectId, Arc<DirectoryNode>>,
    state: RwLock<State>,
    stepping: Mutex<()>,
    drafts: AtomicU64,
    reading: Mutex<Reading>,
}

pub(crate) struct Stepped {
    pub preserved: Vec<RepoPath>,
    pub changed: BTreeSet<RepoPath>,
}

pub fn own_files(dir: &Path) -> PathBuf {
    dir.join(OWN)
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .unwrap_or_default()
}

fn time_of(ns: i64) -> SystemTime {
    let away = Duration::from_nanos(ns.unsigned_abs());
    if ns < 0 { UNIX_EPOCH - away } else { UNIX_EPOCH + away }
}

fn if_there<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(found) => Ok(Some(found)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn as_repo_path(path: &Path) -> Option<RepoPath> {
    RepoPath::new(path.to_str()?).ok()
}

fn ancestors(path: &RepoPath) -> impl Iterator<Item = RepoPath> {
    std::iter::successors(path.parent(), RepoPath::parent)
}

impl Held {
    fn hides(&self, path: &RepoPath) -> bool {
        self.gone.contains(path) || ancestors(path).any(|above| self.gone.contains(&above))
    }

    pub fn time(&self, path: Option<&RepoPath>) -> SystemTime {
        time_of(path.and_then(|path| self.times.get(path)).copied().unwrap_or(self.since_ns))
    }
}

impl Overlay {
    pub fn open(cas: Arc<SegmentCas>, dir: &Path) -> io::Result<Self> {
        let drafts = dir.join(DRAFTS);
        let _absent = if_there(fs::remove_dir_all(&drafts))?;
        for made in [dir.join(OWN), drafts] {
            fs::DirBuilder::new().recursive(true).mode(0o755).create(made)?;
        }
        let mut held = match if_there(fs::read(dir.join(STATE)))? {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => Held {
                since_ns: now_ns(),
                ..Held::default()
            },
        };
        if let Some(log) = if_there(File::open(dir.join(LOG)))? {
            for line in BufReader::new(log).split(b'\n') {
                match serde_json::from_slice::<Logged>(&line?) {
                    Ok(logged) if logged.generation == held.generation => {
                        held.gone.insert(logged.gone);
                    }
                    _ => {}
                }
            }
        }
        let log = Self::settle(dir, &mut held)?;
        Ok(Self {
            cas,
            dir: dir.to_path_buf(),
            listings: DashMap::new(),
            state: RwLock::new(State { held, log, is_log_whole: true }),
            stepping: Mutex::default(),
            drafts: AtomicU64::new(0),
            reading: Mutex::default(),
        })
    }

    fn settle(dir: &Path, held: &mut Held) -> io::Result<File> {
        held.generation += 1;
        write_file_atomic(&dir.join(STATE), &serde_json::to_vec(held)?).map_err(io::Error::other)?;
        File::create(dir.join(LOG))
    }

    fn mend_log(&self, state: &mut State) -> io::Result<()> {
        if !state.is_log_whole {
            state.log = Self::settle(&self.dir, &mut state.held)?;
            state.is_log_whole = true;
        }
        Ok(())
    }

    pub fn look(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn change(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn own(&self, path: &Path) -> PathBuf {
        self.dir.join(OWN).join(path)
    }

    fn listing(&self, tree: &ObjectId) -> io::Result<Arc<DirectoryNode>> {
        if let Some(held) = self.listings.get(tree) {
            return Ok(Arc::clone(&held));
        }
        let found =
            Arc::new(TreeManifestEngine::load_dir(&self.cas, tree).map_err(io::Error::other)?);
        if self.listings.len() >= MOST_LISTINGS {
            self.listings.clear();
        }
        self.listings.insert(*tree, Arc::clone(&found));
        Ok(found)
    }

    fn entry_in(&self, held: &Held, path: Option<&RepoPath>) -> io::Result<Option<DirEntry>> {
        let Some(root) = held.below else {
            return Ok(path.is_none().then_some(DirEntry::Subdir {
                tree_id: ObjectId::ZERO,
            }));
        };
        let mut current = DirEntry::Subdir { tree_id: root.tree };
        for part in path.iter().flat_map(|path| path.as_str().split('/')) {
            let DirEntry::Subdir { tree_id } = current else {
                return Ok(None);
            };
            match self.listing(&tree_id)?.entries.get(part) {
                Some(next) => current = *next,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    pub fn below(&self, held: &Held, path: &Path) -> io::Result<Option<DirEntry>> {
        if path.as_os_str().is_empty() {
            return self.entry_in(held, None);
        }
        let Some(path) = as_repo_path(path) else {
            return Ok(None);
        };
        let view = View {
            hidden: &held.hidden,
            ..View::default()
        };
        if held.hides(&path) || view.is_hidden(&path) {
            return Ok(None);
        }
        self.entry_in(held, Some(&path))
    }

    pub fn find(&self, held: &Held, path: &Path) -> io::Result<Option<Found>> {
        if let Some(own) = if_there(fs::symlink_metadata(self.own(path)))? {
            return Ok(Some(Found::Own(own)));
        }
        Ok(self.below(held, path)?.map(Found::Below))
    }

    pub fn list(&self, held: &Held, path: &Path) -> io::Result<BTreeMap<OsString, Found>> {
        let mut found = BTreeMap::new();
        if let Some(DirEntry::Subdir { tree_id }) = self.below(held, path)?
            && tree_id != ObjectId::ZERO
        {
            let mut folders = Vec::new();
            for name in self.listing(&tree_id)?.entries.keys() {
                if let Some(entry) = self.below(held, &path.join(name))? {
                    if let DirEntry::Subdir { tree_id } = entry
                        && folders.len() < MOST_TOGETHER
                        && !self.listings.contains_key(&tree_id)
                    {
                        folders.push(tree_id);
                    }
                    found.insert(OsString::from(name), Found::Below(entry));
                }
            }
            if let Err(error) = self.cas.bring(&folders) {
                tracing::debug!(%error, "could not fetch the folders inside one ahead");
            }
        }
        if let Some(own) = if_there(fs::read_dir(self.own(path)))? {
            for entry in own {
                let entry = entry?;
                if let Some(meta) = if_there(entry.metadata())? {
                    found.insert(entry.file_name(), Found::Own(meta));
                }
            }
        }
        Ok(found)
    }

    fn mark_gone(&self, state: &mut State, path: &Path) -> io::Result<()> {
        if self.below(&state.held, path)?.is_none() {
            return Ok(());
        }
        if let Some(gone) = as_repo_path(path) {
            self.mend_log(state)?;
            let mut line = serde_json::to_vec(&Logged {
                generation: state.held.generation,
                gone: gone.clone(),
            })?;
            line.push(b'\n');
            let written = state.log.write_all(&line);
            state.logged(written)?;
            state.held.gone.insert(gone);
        }
        Ok(())
    }

    fn own_parents(&self, path: &Path) -> io::Result<()> {
        match path.parent() {
            Some(parent) => {
                fs::DirBuilder::new().recursive(true).mode(0o755).create(self.own(parent))
            }
            None => Ok(()),
        }
    }

    fn stands_in_the_way(&self, path: &Path) -> bool {
        path.ancestors().skip(1).any(|above| {
            fs::symlink_metadata(self.own(above)).is_ok_and(|meta| !meta.is_dir())
        })
    }

    fn draft(&self) -> PathBuf {
        let number = self.drafts.fetch_add(1, Ordering::Relaxed);
        self.dir.join(DRAFTS).join(number.to_string())
    }

    pub fn fetch(&self, path: &Path) -> io::Result<()> {
        let entry = {
            let state = self.look();
            match self.find(&state.held, path)? {
                Some(Found::Below(DirEntry::File(file))) => file,
                _ => return Ok(()),
            }
        };
        self.cas.bring_blobs(&[entry.blob_id]).map_err(io::Error::other)
    }

    pub fn fetch_ahead(&self, path: &Path) -> io::Result<()> {
        let state = self.look();
        let Some(Found::Below(DirEntry::File(file))) = self.find(&state.held, path)? else {
            return Ok(());
        };
        if self.cas.contains(&file.blob_id) {
            return Ok(());
        }
        let folder = path.parent().unwrap_or(Path::new(""));
        {
            let mut reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
            if reading.folder != folder {
                *reading = Reading {
                    folder: folder.to_path_buf(),
                    fetched: 0,
                };
            }
            reading.fetched += 1;
            if reading.fetched <= FETCHED_ALONE {
                return Ok(());
            }
        }
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            return Ok(());
        };
        let Some(DirEntry::Subdir { tree_id }) = self.below(&state.held, folder)? else {
            return Ok(());
        };
        let listing = self.listing(&tree_id)?;
        let mut size = 0;
        let mut together = vec![file.blob_id];
        for (name, entry) in listing.entries.range::<str, _>((Bound::Excluded(name), Bound::Unbounded)) {
            if together.len() >= MOST_TOGETHER || size >= BYTES_AHEAD {
                break;
            }
            if let DirEntry::File(next) = entry
                && next.size <= LARGEST_AHEAD
                && !self.cas.contains(&next.blob_id)
                && self.below(&state.held, &folder.join(name))?.is_some()
            {
                size += next.size;
                together.push(next.blob_id);
            }
        }
        drop(state);
        if let Err(error) = self.cas.bring_blobs(&together) {
            tracing::debug!(%error, "could not fetch the files beside one ahead");
        }
        Ok(())
    }

    fn keep_contents(&self, step: &Step) -> Result<(), StorageError> {
        let mut waiting = Vec::new();
        let mut size = 0;
        for set in step.sets.iter().filter(|set| set.becomes == Becomes::SameBelow) {
            let Some(stamp) = set.expected else {
                continue;
            };
            let own = self.own(Path::new(set.path.as_str()));
            if stamp.size > KEPT_AT_ONCE {
                self.cas.put_blob_from(&mut File::open(own)?)?;
                continue;
            }
            let bytes = if stamp.mode == FileMode::Symlink {
                fs::read_link(own)?.into_os_string().into_encoded_bytes()
            } else {
                fs::read(own)?
            };
            size += stamp.size;
            waiting.extend(self.cas.encode_blob(&bytes).1);
            if size >= KEPT_AT_ONCE {
                self.cas.put_batch(&std::mem::take(&mut waiting))?;
                size = 0;
            }
        }
        self.cas.put_batch(&waiting).map(drop)
    }

    fn write_out(&self, file: &FileEntry, empty: bool, time: SystemTime, to: &Path) -> io::Result<()> {
        if file.mode == FileMode::Symlink {
            let target = self.cas.get_blob_bytes(&file.blob_id).map_err(io::Error::other)?;
            return symlink(OsStr::from_bytes(&target), to);
        }
        let mode = if file.mode == FileMode::Executable { 0o755 } else { 0o644 };
        let mut out = OpenOptions::new().write(true).create_new(true).mode(mode).open(to)?;
        out.set_permissions(Permissions::from_mode(mode))?;
        if !empty {
            self.cas.copy_blob(&file.blob_id, &mut out).map_err(io::Error::other)?;
            out.set_times(FileTimes::new().set_modified(time))?;
        }
        Ok(())
    }

    pub fn make_own(&self, state: &State, path: &Path, empty: bool) -> io::Result<()> {
        match self.find(&state.held, path)? {
            Some(Found::Own(_)) => Ok(()),
            Some(Found::Below(DirEntry::Subdir { .. })) => {
                fs::DirBuilder::new().recursive(true).mode(0o755).create(self.own(path))
            }
            Some(Found::Below(DirEntry::File(file))) => {
                let draft = self.draft();
                let time = state.held.time(as_repo_path(path).as_ref());
                self.write_out(&file, empty, time, &draft)?;
                self.own_parents(path)?;
                fs::rename(draft, self.own(path))
            }
            None => Err(Errno::NOENT.into()),
        }
    }

    fn free(&self, state: &State, path: &Path) -> io::Result<()> {
        match self.find(&state.held, path)? {
            Some(_) => Err(Errno::EXIST.into()),
            None => self.own_parents(path),
        }
    }

    pub fn sync_names(&self, path: &Path) -> io::Result<()> {
        let is_whole = {
            let state = self.look();
            state.is_log_whole && state.log.sync_data().is_ok()
        };
        if !is_whole {
            let mut state = self.change();
            state.is_log_whole = false;
            self.mend_log(&mut state)?;
        }
        self.keep_names([self.own(path).as_path()])
    }

    fn keep_names<'a>(&self, changed: impl IntoIterator<Item = &'a Path>) -> io::Result<()> {
        sync_dirs(&self.dir, changed).map_err(io::Error::other)
    }

    pub fn create(&self, state: &mut State, path: &Path, mode: u32) -> io::Result<File> {
        self.free(state, path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(self.own(path))?;
        file.set_permissions(Permissions::from_mode(mode))?;
        Ok(file)
    }

    pub fn make_directory(&self, state: &mut State, path: &Path, mode: u32) -> io::Result<()> {
        self.free(state, path)?;
        let own = self.own(path);
        fs::create_dir(&own)?;
        fs::set_permissions(own, Permissions::from_mode(mode))
    }

    pub fn make_link(&self, state: &mut State, path: &Path, target: &Path) -> io::Result<()> {
        self.free(state, path)?;
        symlink(target, self.own(path))
    }

    fn is_directory(found: &Found) -> bool {
        match found {
            Found::Own(meta) => meta.is_dir(),
            Found::Below(entry) => matches!(entry, DirEntry::Subdir { .. }),
        }
    }

    pub fn remove(&self, state: &mut State, path: &Path, directory: bool) -> io::Result<()> {
        let found = self.find(&state.held, path)?.ok_or(Errno::NOENT)?;
        match (Self::is_directory(&found), directory) {
            (true, false) => return Err(Errno::ISDIR.into()),
            (false, true) => return Err(Errno::NOTDIR.into()),
            (true, true) if !self.list(&state.held, path)?.is_empty() => {
                return Err(Errno::NOTEMPTY.into());
            }
            _ => {}
        }
        self.mark_gone(state, path)?;
        match found {
            Found::Own(_) if directory => fs::remove_dir(self.own(path)),
            Found::Own(_) => fs::remove_file(self.own(path)),
            Found::Below(_) => Ok(()),
        }
    }

    pub fn rename(
        &self,
        state: &mut State,
        from: &Path,
        to: &Path,
        may_replace: bool,
    ) -> io::Result<()> {
        let source = self.find(&state.held, from)?.ok_or(Errno::NOENT)?;
        let directory = Self::is_directory(&source);
        if directory && self.below(&state.held, from)?.is_some() {
            return Err(Errno::XDEV.into());
        }
        if let Some(target) = self.find(&state.held, to)? {
            if !may_replace {
                return Err(Errno::EXIST.into());
            }
            if from == to {
                return Ok(());
            }
            if directory {
                self.remove(state, to, true)?;
            } else if Self::is_directory(&target) {
                return Err(Errno::ISDIR.into());
            }
        }
        self.make_own(state, from, false)?;
        self.own_parents(to)?;
        self.mark_gone(state, from)?;
        fs::rename(self.own(from), self.own(to))
    }

    fn prune(&self, path: &Path) {
        for above in path.ancestors().skip(1) {
            if above.as_os_str().is_empty() || fs::remove_dir(self.own(above)).is_err() {
                break;
            }
        }
    }

    fn changes_below(&self, held: &Held, step: &Step) -> io::Result<BTreeSet<RepoPath>> {
        let (Some(old), Some(new)) = (held.below, step.below) else {
            return Ok(BTreeSet::new());
        };
        let mut changed: BTreeSet<RepoPath> = TreeManifestEngine::diff_view(
            &TreeStager::new(&self.cas),
            Some(&old.tree),
            Some(&new.tree),
            &View::default(),
        )
        .map_err(io::Error::other)?
        .into_keys()
        .collect();
        if held.hidden != step.hidden {
            let moved = |one: &[RepoPath], other: &[RepoPath]| -> Vec<RepoPath> {
                one.iter().filter(|path| !other.contains(path)).cloned().collect()
            };
            changed.extend(moved(&held.hidden, &step.hidden));
            changed.extend(moved(&step.hidden, &held.hidden));
        }
        Ok(changed)
    }

    pub fn step(&self, step: &Step, in_use: &dyn Fn() -> Vec<PathBuf>) -> io::Result<Stepped> {
        let _alone = self.stepping.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = self.look().held.clone();
        let mut changed = self.changes_below(&next, step)?;
        next.below = step.below;
        next.hidden.clone_from(&step.hidden);
        self.entry_in(&next, None)?;
        if let Some(point) = step.below {
            self.listing(&point.tree)?;
        }
        if let Err(error) = self.keep_contents(step) {
            tracing::warn!(%error, "the files that landed will be fetched when they are read again");
        }
        let now = now_ns();
        next.times.extend(changed.iter().map(|path| (path.clone(), now)));

        let mut state = self.change();
        let in_use = in_use();
        next.gone.clone_from(&state.held.gone);
        let mut preserved = Vec::new();
        let mut removed_last = Vec::new();
        let mut emptied = Vec::new();
        let is_nothing = |set: &&Set| set.becomes == Becomes::Nothing;
        let (first, then): (Vec<&Set>, Vec<&Set>) = step.sets.iter().partition(is_nothing);
        for set in first.into_iter().chain(then) {
            let path = Path::new(set.path.as_str());
            let own = self.own(path);
            if FileStamp::at(&own) != set.expected {
                preserved.push(set.path.clone());
                continue;
            }
            if set.becomes == Becomes::SameBelow && in_use.iter().any(|open| open == path) {
                continue;
            }
            match &set.becomes {
                Becomes::Nothing => {
                    let below = self.entry_in(&next, Some(&set.path))?;
                    if matches!(below, Some(DirEntry::File(_))) {
                        next.gone.insert(set.path.clone());
                        emptied.push(set.path.clone());
                    }
                    if set.expected.is_some() {
                        fs::remove_file(&own)?;
                        self.prune(path);
                    }
                }
                Becomes::AsBelow | Becomes::SameBelow => {
                    next.gone.remove(&set.path);
                    let time = match (&set.becomes, set.expected) {
                        (Becomes::SameBelow, Some(stamp)) => i64::try_from(stamp.mtime_ns).ok(),
                        _ => None,
                    };
                    next.times.insert(set.path.clone(), time.unwrap_or(now));
                    if set.expected.is_some() {
                        removed_last.push((path, own));
                    }
                }
                Becomes::Moved(draft) => {
                    match self.own_parents(path) {
                        Err(error) if self.stands_in_the_way(path) => {
                            tracing::warn!(path = %path.display(), %error, "kept a file in the way");
                            preserved.push(set.path.clone());
                            continue;
                        }
                        other => other?,
                    }
                    remove_empty_directories(&own);
                    fs::rename(draft, &own)?;
                }
            }
            changed.insert(set.path.clone());
        }
        for path in emptied {
            for above in ancestors(&path) {
                let place = Path::new(above.as_str());
                if self.below(&next, place)?.is_none() || !self.list(&next, place)?.is_empty() {
                    break;
                }
                next.gone.retain(|gone| !gone.matches_prefix(&above));
                let _absent = if_there(fs::remove_dir(self.own(place)))?;
                next.gone.insert(above);
            }
        }
        if next.times.len() > MOST_TIMES {
            next.times.clear();
            next.since_ns = now;
        }
        let mut kept = BTreeSet::new();
        for gone in std::mem::take(&mut next.gone) {
            if self.entry_in(&next, Some(&gone))?.is_some() {
                kept.insert(gone);
            }
        }
        next.gone = kept;
        next.generation = state.held.generation;
        let log = Self::settle(&self.dir, &mut next);
        state.log = state.logged(log)?;
        state.is_log_whole = true;
        state.held = next;
        for (path, own) in removed_last {
            fs::remove_file(own)?;
            self.prune(path);
        }
        let places: Vec<PathBuf> =
            step.sets.iter().map(|set| self.own(Path::new(set.path.as_str()))).collect();
        self.keep_names(places.iter().filter_map(|place| place.parent()))?;
        Ok(Stepped { preserved, changed })
    }
}

fn remove_empty_directories(path: &Path) {
    if let Ok(children) = fs::read_dir(path) {
        for child in children.flatten() {
            if child.file_type().is_ok_and(|kind| kind.is_dir()) {
                remove_empty_directories(&child.path());
            }
        }
        let _left = fs::remove_dir(path);
    }
}
