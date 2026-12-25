use crate::contents::Contents;
use crate::names::{Names, ROOT};
use crate::overlay::{Found, Held, Overlay, State, Step};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags,
    KernelConfig, LockOwner,
    Mode, Notifier, OpenAccMode, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
    SecurityContext, SetAttr, TimeOrNow, WriteFlags,
};
use oaktree_core::{FileMode, RepoPath};
use oaktree_derive::DirEntry;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_NOW, UTIME_OMIT};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockWriteGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FOREVER: Duration = Duration::from_secs(365 * 24 * 3600);
const BLOCK: u32 = 4096;
const SOME_INODE: u64 = 0xffff_ffff;

type Done<T> = Result<T, Errno>;

enum Open {
    Blob(Contents, FileAttr),
    File(File),
    Directory(Mutex<Vec<(OsString, FileType)>>),
}

pub struct Live {
    pub(crate) overlay: Overlay,
    names: Mutex<Names>,
    open: RwLock<HashMap<u64, (INodeNo, Arc<Open>)>>,
    next_handle: AtomicU64,
    owner: (u32, u32),
}

pub struct LiveFs(pub Arc<Live>);

fn failed(what: &Path, error: io::Error) -> Errno {
    if error.raw_os_error().is_none() {
        tracing::warn!(path = %what.display(), %error, "a file could not be read");
    }
    error.into()
}

fn kind_of(found: &Found) -> FileType {
    match found {
        Found::Own(meta) => FileType::from_std(meta.file_type()).unwrap_or(FileType::RegularFile),
        Found::Below(DirEntry::Subdir { .. }) => FileType::Directory,
        Found::Below(DirEntry::File(file)) if file.mode == FileMode::Symlink => FileType::Symlink,
        Found::Below(DirEntry::File(_)) => FileType::RegularFile,
    }
}

fn timespec(time: Option<TimeOrNow>) -> Timespec {
    match time {
        None => Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
        Some(TimeOrNow::Now) => Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_NOW,
        },
        Some(TimeOrNow::SpecificTime(time)) => match time.duration_since(UNIX_EPOCH) {
            Ok(since) => Timespec::try_from(since),
            Err(before) => Timespec::try_from(before.duration()).map(|until| -until),
        }
        .unwrap_or_default(),
    }
}

impl Live {
    pub fn new(overlay: Overlay) -> Self {
        Self {
            overlay,
            names: Mutex::default(),
            open: RwLock::default(),
            next_handle: AtomicU64::new(1),
            owner: (
                rustix::process::geteuid().as_raw(),
                rustix::process::getegid().as_raw(),
            ),
        }
    }

    fn names(&self) -> MutexGuard<'_, Names> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn path(&self, ino: INodeNo) -> Done<PathBuf> {
        self.names().path(ino.0).ok_or(Errno::ENOENT)
    }

    fn attributes(&self, ino: u64, held: &Held, path: &Path, found: &Found) -> Done<FileAttr> {
        let attributes = match found {
            Found::Own(meta) => FileAttr {
                ino: INodeNo(ino),
                ..FileAttr::try_from(meta).map_err(|error| failed(path, error))?
            },
            Found::Below(entry) => {
                let (perm, size) = match entry {
                    DirEntry::Subdir { .. } => (0o755, 0),
                    DirEntry::File(file) => match file.mode {
                        FileMode::Regular => (0o644, file.size),
                        FileMode::Executable => (0o755, file.size),
                        FileMode::Symlink => (0o777, file.size),
                    },
                };
                let time: SystemTime =
                    held.time(path.to_str().and_then(|path| RepoPath::new(path).ok()).as_ref());
                FileAttr {
                    ino: INodeNo(ino),
                    size,
                    blocks: size.div_ceil(512),
                    atime: time,
                    mtime: time,
                    ctime: time,
                    crtime: time,
                    kind: kind_of(found),
                    perm,
                    nlink: 1,
                    uid: self.owner.0,
                    gid: self.owner.1,
                    rdev: 0,
                    blksize: BLOCK,
                    flags: 0,
                }
            }
        };
        Ok(attributes)
    }

    fn describe(&self, held: &Held, ino: u64, path: &Path) -> Done<FileAttr> {
        let found = self
            .overlay
            .find(held, path)
            .map_err(|error| failed(path, error))?
            .ok_or(Errno::ENOENT)?;
        self.attributes(ino, held, path, &found)
    }

    fn enter(&self, held: &Held, parent: INodeNo, name: &OsStr, path: &Path) -> Done<FileAttr> {
        let mut attributes = self.describe(held, 0, path)?;
        attributes.ino = INodeNo(self.names().looked_up(parent.0, name));
        Ok(attributes)
    }

    fn keep(&self, ino: INodeNo, open: Open) -> FileHandle {
        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.open
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(handle, (ino, Arc::new(open)));
        FileHandle(handle)
    }

    fn opened(&self, handle: FileHandle) -> Done<Arc<Open>> {
        let open = self.open.read().unwrap_or_else(PoisonError::into_inner);
        open.get(&handle.0).map(|(_, open)| Arc::clone(open)).ok_or(Errno::EBADF)
    }

    fn still_open(&self, ino: INodeNo) -> Option<Arc<Open>> {
        let open = self.open.read().unwrap_or_else(PoisonError::into_inner);
        open.values().find(|(held, _)| *held == ino).map(|(_, open)| Arc::clone(open))
    }

    fn look_at(&self, ino: INodeNo, handle: Option<FileHandle>) -> Done<FileAttr> {
        let state = self.overlay.look();
        let known = handle.and_then(|handle| self.opened(handle).ok());
        let path = self.path(ino);
        let open = match &path {
            Ok(_) => known,
            Err(_) => known.or_else(|| self.still_open(ino)),
        };
        match (open.as_deref(), path) {
            (Some(Open::File(file)), _) => {
                self.attributes(ino.0, &state.held, Path::new(""), &Found::Own(file.metadata()?))
            }
            (Some(Open::Blob(_, attributes)), Err(_)) => Ok(*attributes),
            (_, path) => self.describe(&state.held, ino.0, &path?),
        }
    }

    fn close(&self, handle: FileHandle) {
        self.open.write().unwrap_or_else(PoisonError::into_inner).remove(&handle.0);
    }

    fn changing<T>(
        &self,
        path: &Path,
        change: impl FnOnce(&mut State) -> io::Result<T>,
    ) -> Done<(RwLockWriteGuard<'_, State>, T)> {
        let mut state = self.overlay.change();
        let made = change(&mut state).map_err(|error| failed(path, error))?;
        Ok((state, made))
    }

    fn own_copy(&self, ino: INodeNo, path: &Path, empty: bool) -> Done<RwLockWriteGuard<'_, State>> {
        if !empty {
            self.overlay.fetch(path).map_err(|error| failed(path, error))?;
        }
        let (state, ()) =
            self.changing(path, |state| self.overlay.make_own(state, path, empty))?;
        self.follow(&state.held, ino, path)?;
        Ok(state)
    }

    fn follow(&self, held: &Held, ino: INodeNo, path: &Path) -> Done<()> {
        let mut open = self.open.write().unwrap_or_else(PoisonError::into_inner);
        for (_, reading) in open.values_mut().filter(|(of, _)| *of == ino) {
            if matches!(**reading, Open::Blob(..)) {
                *reading = Arc::new(self.open_at(held, (ino, path), None)?);
            }
        }
        Ok(())
    }

    fn open_file(&self, ino: INodeNo, flags: OpenFlags) -> Done<FileHandle> {
        let path = self.path(ino)?;
        let empties = flags.0 & rustix::fs::OFlags::TRUNC.bits().cast_signed() != 0;
        let writes = flags.acc_mode() != OpenAccMode::O_RDONLY || empties;
        if writes {
            let state = self.own_copy(ino, &path, empties)?;
            let open = self.open_at(&state.held, (ino, &path), Some(empties))?;
            return Ok(self.keep(ino, open));
        }
        self.overlay.fetch_ahead(&path).map_err(|error| failed(&path, error))?;
        let state = self.overlay.look();
        let open = self.open_at(&state.held, (ino, &path), None)?;
        Ok(self.keep(ino, open))
    }

    fn open_at(
        &self,
        held: &Held,
        (ino, path): (INodeNo, &Path),
        empties: Option<bool>,
    ) -> Done<Open> {
        let bad = |error| failed(path, error);
        let (writes, empties) = (empties.is_some(), empties == Some(true));
        match self.overlay.find(held, path).map_err(bad)?.ok_or(Errno::ENOENT)? {
            Found::Below(DirEntry::Subdir { .. }) => Err(Errno::EISDIR),
            found @ Found::Below(DirEntry::File(file)) => {
                let attributes = self.attributes(ino.0, held, path, &found)?;
                Contents::open(&self.overlay.cas, &file.blob_id)
                    .map(|contents| Open::Blob(contents, attributes))
                    .map_err(|error| bad(io::Error::other(error)))
            }
            Found::Own(_) => {
                let place = self.overlay.own(path);
                let open = |reads: bool| {
                    OpenOptions::new()
                        .read(reads)
                        .write(writes)
                        .truncate(empties)
                        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
                        .open(&place)
                };
                match open(true) {
                    Err(error) if writes && error.kind() == io::ErrorKind::PermissionDenied => {
                        open(false)
                    }
                    other => other,
                }
                .map(Open::File)
                .map_err(bad)
            }
        }
    }

    fn change_attributes(&self, ino: INodeNo, new: &SetAttr, open: Option<FileHandle>) -> Done<FileAttr> {
        let mine = |id: Option<u32>, own: u32| id.is_none_or(|id| id == own);
        if !mine(new.uid, self.owner.0) || !mine(new.gid, self.owner.1) {
            return Err(Errno::EPERM);
        }
        let times = Timestamps {
            last_access: timespec(new.atime),
            last_modification: timespec(new.mtime),
        };
        let retimed = new.atime.is_some() || new.mtime.is_some();
        let open = open
            .and_then(|handle| self.opened(handle).ok())
            .or_else(|| self.path(ino).err().and_then(|_| self.still_open(ino)));
        if let Some(Open::File(file)) = open.as_deref() {
            let bad = |error| failed(Path::new("an open file"), error);
            if let Some(size) = new.size {
                file.set_len(size).map_err(bad)?;
            }
            if let Some(mode) = new.mode {
                file.set_permissions(Permissions::from_mode(mode.bits().into())).map_err(bad)?;
            }
            if retimed {
                rustix::fs::futimens(file, &times).map_err(|error| bad(error.into()))?;
            }
            let found = Found::Own(file.metadata().map_err(bad)?);
            return self.attributes(ino.0, &self.overlay.look().held, Path::new(""), &found);
        }
        let path = self.path(ino)?;
        let bad = |error| failed(&path, error);
        if new.size.is_some() || new.mode.is_some() || retimed {
            let _state = self.own_copy(ino, &path, new.size == Some(0))?;
            let place = self.overlay.own(&path);
            if let Some(size) = new.size {
                OpenOptions::new().write(true).open(&place).and_then(|f| f.set_len(size)).map_err(bad)?;
            }
            if let Some(mode) = new.mode {
                let mode = Permissions::from_mode(mode.bits().into());
                std::fs::set_permissions(&place, mode).map_err(bad)?;
            }
            if retimed {
                rustix::fs::utimensat(CWD, &place, &times, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|error| bad(error.into()))?;
            }
        }
        self.describe(&self.overlay.look().held, ino.0, &path)
    }

    fn names_in(&self, ino: INodeNo) -> Done<Vec<(OsString, FileType)>> {
        let path = self.path(ino)?;
        let state = self.overlay.look();
        let found =
            self.overlay.list(&state.held, &path).map_err(|error| failed(&path, error))?;
        let dots = [".", ".."].map(|dot| (OsString::from(dot), FileType::Directory));
        Ok(dots
            .into_iter()
            .chain(found.iter().map(|(name, found)| (name.clone(), kind_of(found))))
            .collect())
    }

    pub fn step(&self, step: &Step, notifier: &Notifier) -> io::Result<Vec<RepoPath>> {
        let in_use = || {
            let open = self.open.read().unwrap_or_else(PoisonError::into_inner);
            let names = self.names();
            open.values().filter_map(|(ino, _)| names.path(ino.0)).collect()
        };
        let done = self.overlay.step(step, &in_use)?;
        let mut stale: BTreeSet<PathBuf> =
            done.changed.iter().map(|path| PathBuf::from(path.as_str())).collect();
        {
            let state = self.overlay.look();
            let mut checked = BTreeSet::new();
            for path in &done.changed {
                for above in Path::new(path.as_str()).ancestors().skip(1) {
                    if above.as_os_str().is_empty() || !checked.insert(above.to_path_buf()) {
                        continue;
                    }
                    let still = match self.overlay.find(&state.held, above)? {
                        Some(found) => kind_of(&found) == FileType::Directory,
                        None => false,
                    };
                    if !still {
                        stale.insert(above.to_path_buf());
                    }
                }
            }
        }
        let mut told: Vec<(u64, OsString)> = Vec::new();
        {
            let mut names = self.names();
            for path in stale {
                if let Some((parent, ino)) = names.find(&path)
                    && ino != ROOT
                    && let Some(name) = path.file_name()
                {
                    names.detach(parent, name);
                    told.push((parent, name.to_os_string()));
                }
            }
        }
        for (parent, name) in told {
            match notifier.inval_entry(INodeNo(parent), &name) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(done.preserved)
    }
}

macro_rules! answer {
    ($reply:ident, $work:expr, |$found:pat_param| $send:expr) => {
        match $work {
            Ok($found) => $send,
            Err(error) => $reply.error(error),
        }
    };
}

impl Filesystem for LiveFs {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if config.add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC).is_err() {
            tracing::debug!("files are fetched before they are replaced");
        }
        Ok(())
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let state = self.0.overlay.look();
        let found = self
            .0
            .path(parent)
            .and_then(|above| self.0.enter(&state.held, parent, name, &above.join(name)));
        answer!(reply, found, |found| reply.entry(&FOREVER, &found, Generation(0)));
    }

    fn forget(&self, _: &Request, ino: INodeNo, times: u64) {
        self.0.names().forget(ino.0, times);
    }

    fn getattr(&self, _: &Request, ino: INodeNo, handle: Option<FileHandle>, reply: ReplyAttr) {
        answer!(reply, self.0.look_at(ino, handle), |found| reply.attr(&FOREVER, &found));
    }

    fn setattr(
        &self,
        _: &Request,
        ino: INodeNo,
        changes: SetAttr,
        handle: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        let changed = self.0.change_attributes(ino, &changes, handle);
        answer!(reply, changed, |found| reply.attr(&FOREVER, &found));
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        let read = || {
            let path = self.0.path(ino)?;
            let state = self.0.overlay.look();
            let bad = |error| failed(&path, error);
            match self.0.overlay.find(&state.held, &path).map_err(bad)? {
                Some(Found::Own(_)) => std::fs::read_link(self.0.overlay.own(&path))
                    .map(|target| target.as_os_str().as_bytes().to_vec())
                    .map_err(bad),
                Some(Found::Below(DirEntry::File(file))) => self
                    .0
                    .overlay
                    .cas
                    .get_blob_bytes(&file.blob_id)
                    .map_err(|error| bad(io::Error::other(error))),
                _ => Err(Errno::EINVAL),
            }
        };
        answer!(reply, read(), |target| reply.data(&target));
    }

    fn mknod(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        kind: FileType,
        mode: Mode,
        _: Mode,
        _: u32,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if kind != FileType::RegularFile {
            return reply.error(Errno::EPERM);
        }
        let made = self.0.path(parent).map(|above| above.join(name)).and_then(|path| {
            let (state, _) = self
                .0
                .changing(&path, |state| self.0.overlay.create(state, &path, mode.bits().into()))?;
            let found = self.0.enter(&state.held, parent, name, &path)?;
            Ok((state, found))
        });
        answer!(reply, made, |(_state, found)| reply.entry(&FOREVER, &found, Generation(0)));
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let made = self.0.path(parent).map(|above| above.join(name)).and_then(|path| {
            let (state, ()) = self.0.changing(&path, |state| {
                self.0.overlay.make_directory(state, &path, mode.bits().into())
            })?;
            let found = self.0.enter(&state.held, parent, name, &path)?;
            Ok((state, found))
        });
        answer!(reply, made, |(_state, found)| reply.entry(&FOREVER, &found, Generation(0)));
    }

    fn symlink(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let made = self.0.path(parent).map(|above| above.join(name)).and_then(|path| {
            let (state, ()) =
                self.0.changing(&path, |state| self.0.overlay.make_link(state, &path, target))?;
            let found = self.0.enter(&state.held, parent, name, &path)?;
            Ok((state, found))
        });
        answer!(reply, made, |(_state, found)| reply.entry(&FOREVER, &found, Generation(0)));
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        answer!(reply, self.take_away(parent, name, false), |()| reply.ok());
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        answer!(reply, self.take_away(parent, name, true), |()| reply.ok());
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if !RenameFlags::RENAME_NOREPLACE.contains(flags) {
            return reply.error(Errno::EINVAL);
        }
        let done = || {
            let from = self.0.path(parent)?.join(name);
            let to = self.0.path(new_parent)?.join(new_name);
            self.0.overlay.fetch(&from).map_err(|error| failed(&from, error))?;
            let (state, ()) = self.0.changing(&from, |state| {
                self.0.overlay.rename(state, &from, &to, flags.is_empty())
            })?;
            if from == to {
                return Ok(());
            }
            let moved = self.0.names().find(&from);
            self.0.names().rename((parent.0, name), (new_parent.0, new_name));
            match moved {
                Some((_, ino)) => self.0.follow(&state.held, INodeNo(ino), &to),
                None => Ok(()),
            }
        };
        answer!(reply, done(), |()| reply.ok());
    }

    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        answer!(reply, self.0.open_file(ino, flags), |handle| {
            reply.opened(handle, FopenFlags::FOPEN_KEEP_CACHE);
        });
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        _: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let made = self.0.path(parent).map(|above| above.join(name)).and_then(|path| {
            let (state, file) = self
                .0
                .changing(&path, |state| self.0.overlay.create(state, &path, mode.bits().into()))?;
            let found = self.0.enter(&state.held, parent, name, &path)?;
            Ok((state, file, found))
        });
        answer!(reply, made, |(_state, file, found)| {
            let handle = self.0.keep(found.ino, Open::File(file));
            reply.created(&FOREVER, &found, Generation(0), handle, FopenFlags::FOPEN_KEEP_CACHE);
        });
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        handle: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let read = || match &*self.0.opened(handle)? {
            Open::Blob(contents, _) => contents
                .read(&self.0.overlay.cas, offset, size)
                .map_err(|error| failed(Path::new("an open file"), io::Error::other(error))),
            Open::File(file) => {
                let mut bytes = vec![0; size as usize];
                let mut filled = 0;
                while filled < bytes.len() {
                    match file.read_at(&mut bytes[filled..], offset + filled as u64) {
                        Ok(0) => break,
                        Ok(more) => filled += more,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                bytes.truncate(filled);
                Ok(bytes)
            }
            Open::Directory(_) => Err(Errno::EISDIR),
        };
        answer!(reply, read(), |bytes| reply.data(&bytes));
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        handle: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let written = || match &*self.0.opened(handle)? {
            Open::File(file) => {
                file.write_all_at(data, offset)?;
                u32::try_from(data.len()).map_err(|_| Errno::EINVAL)
            }
            _ => Err(Errno::EBADF),
        };
        answer!(reply, written(), |size| reply.written(size));
    }

    fn flush(&self, _: &Request, _: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        handle: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.0.close(handle);
        reply.ok();
    }

    fn fsync(&self, _: &Request, _: INodeNo, handle: FileHandle, _: bool, reply: ReplyEmpty) {
        let synced = || match &*self.0.opened(handle)? {
            Open::File(file) => Ok(file.sync_all()?),
            _ => Ok(()),
        };
        answer!(reply, synced(), |()| reply.ok());
    }

    fn opendir(&self, _: &Request, ino: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        reply.opened(self.0.keep(ino, Open::Directory(Mutex::default())), FopenFlags::empty());
    }

    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        handle: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let open = match self.0.opened(handle) {
            Ok(open) => open,
            Err(error) => return reply.error(error),
        };
        let Open::Directory(listing) = &*open else {
            return reply.error(Errno::ENOTDIR);
        };
        let mut listing = listing.lock().unwrap_or_else(PoisonError::into_inner);
        if offset == 0 {
            match self.0.names_in(ino) {
                Ok(names) => *listing = names,
                Err(error) => return reply.error(error),
            }
        }
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (at, (name, kind)) in listing.iter().enumerate().skip(start) {
            let number = match at {
                0 => ino.0,
                1 => self.0.names().parent(ino.0),
                _ => SOME_INODE,
            };
            if reply.add(INodeNo(number), at as u64 + 1, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _: &Request, _: INodeNo, handle: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.0.close(handle);
        reply.ok();
    }

    fn fsyncdir(&self, _: &Request, ino: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        let synced = self.0.path(ino).and_then(|path| Ok(self.0.overlay.sync_names(&path)?));
        answer!(reply, synced, |()| reply.ok());
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        let found = rustix::fs::statvfs(self.0.overlay.own(Path::new("")));
        answer!(reply, found.map_err(|error| Errno::from(io::Error::from(error))), |found| {
            reply.statfs(
                found.f_blocks,
                found.f_bfree,
                found.f_bavail,
                found.f_files,
                found.f_ffree,
                u32::try_from(found.f_bsize).unwrap_or(BLOCK),
                255,
                u32::try_from(found.f_frsize).unwrap_or(BLOCK),
            );
        });
    }
}

impl LiveFs {
    fn take_away(&self, parent: INodeNo, name: &OsStr, directory: bool) -> Done<()> {
        let path = self.0.path(parent)?.join(name);
        let (_state, ()) =
            self.0.changing(&path, |state| self.0.overlay.remove(state, &path, directory))?;
        self.0.names().detach(parent.0, name);
        Ok(())
    }
}
