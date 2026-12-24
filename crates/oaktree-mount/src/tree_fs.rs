use crate::contents::Contents;
use crate::{Witness, file_time};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, Request,
};
use oaktree_core::{FileMode, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::{DirEntry, FileEntry, TreeManifestEngine, View};
use oaktree_storage::SegmentCas;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::Duration;

const FOREVER: Duration = Duration::from_secs(365 * 24 * 3600);
const BLOCK: u32 = 4096;

struct Listing {
    entries: Vec<(String, DirEntry)>,
}

impl Listing {
    fn find(&self, name: &str) -> Option<DirEntry> {
        let at = self.entries.binary_search_by(|(held, _)| held.as_str().cmp(name)).ok()?;
        self.entries.get(at).map(|(_, entry)| *entry)
    }
}

enum What {
    Directory {
        tree: ObjectId,
        listing: OnceLock<Arc<Listing>>,
    },
    File(FileEntry),
}

struct Node {
    parent: u64,
    path: Option<RepoPath>,
    what: What,
}

#[derive(Default)]
struct Nodes {
    all: Vec<Arc<Node>>,
    children: HashMap<u64, HashMap<String, u64>>,
}

pub struct TreeFs {
    cas: Arc<SegmentCas>,
    hidden: Vec<RepoPath>,
    witness: Arc<Witness>,
    nodes: RwLock<Nodes>,
    open: RwLock<HashMap<u64, Arc<Contents>>>,
    next_handle: AtomicU64,
    owner: (u32, u32),
}

fn kind_of(entry: &DirEntry) -> FileType {
    match entry {
        DirEntry::Subdir { .. } => FileType::Directory,
        DirEntry::File(file) if file.mode == FileMode::Symlink => FileType::Symlink,
        DirEntry::File(_) => FileType::RegularFile,
    }
}

impl TreeFs {
    pub fn new(
        cas: Arc<SegmentCas>,
        tree: ObjectId,
        hidden: Vec<RepoPath>,
        witness: Arc<Witness>,
    ) -> Self {
        let root = Node {
            parent: INodeNo::ROOT.0,
            path: None,
            what: What::Directory {
                tree,
                listing: OnceLock::new(),
            },
        };
        Self {
            cas,
            hidden,
            witness,
            nodes: RwLock::new(Nodes {
                all: vec![Arc::new(root)],
                children: HashMap::new(),
            }),
            open: RwLock::default(),
            next_handle: AtomicU64::new(1),
            owner: (
                rustix::process::geteuid().as_raw(),
                rustix::process::getegid().as_raw(),
            ),
        }
    }

    fn failed(&self, what: &str, error: impl std::fmt::Display) -> Errno {
        tracing::warn!(what, %error, "a file of the tree could not be read");
        self.witness.note().trouble.get_or_insert_with(|| format!("{what}: {error}"));
        Errno::EIO
    }

    fn node(&self, ino: INodeNo) -> Result<Arc<Node>, Errno> {
        let at = usize::try_from(ino.0).ok().and_then(|ino| ino.checked_sub(1));
        let nodes = self.nodes.read().unwrap_or_else(PoisonError::into_inner);
        at.and_then(|at| nodes.all.get(at)).cloned().ok_or(Errno::ENOENT)
    }

    fn listing(&self, node: &Node) -> Result<Arc<Listing>, Errno> {
        let What::Directory { tree, listing } = &node.what else {
            return Err(Errno::ENOTDIR);
        };
        if let Some(listing) = listing.get() {
            return Ok(Arc::clone(listing));
        }
        let place = node.path.as_ref().map_or("", RepoPath::as_str);
        let found = TreeManifestEngine::load_dir(&self.cas, tree)
            .map_err(|error| self.failed(place, error))?;
        let view = View {
            hidden: &self.hidden,
            ..View::default()
        };
        let entries = found
            .entries
            .into_iter()
            .filter(|(name, _)| {
                child_path(node, name).is_some_and(|path| !view.is_hidden(&path))
            })
            .collect();
        Ok(Arc::clone(listing.get_or_init(|| Arc::new(Listing { entries }))))
    }

    fn child(&self, parent: INodeNo, node: &Node, name: &str, entry: DirEntry) -> u64 {
        let mut nodes = self.nodes.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = nodes.children.get(&parent.0).and_then(|names| names.get(name)) {
            return *known;
        }
        nodes.all.push(Arc::new(Node {
            parent: parent.0,
            path: child_path(node, name),
            what: match entry {
                DirEntry::Subdir { tree_id } => What::Directory {
                    tree: tree_id,
                    listing: OnceLock::new(),
                },
                DirEntry::File(file) => What::File(file),
            },
        }));
        let ino = nodes.all.len() as u64;
        nodes.children.entry(parent.0).or_default().insert(name.to_string(), ino);
        ino
    }

    fn attributes(&self, ino: u64, what: &What) -> FileAttr {
        let (kind, perm, size) = match what {
            What::Directory { .. } => (FileType::Directory, 0o755, 0),
            What::File(file) => match file.mode {
                FileMode::Regular => (FileType::RegularFile, 0o644, file.size),
                FileMode::Executable => (FileType::RegularFile, 0o755, file.size),
                FileMode::Symlink => (FileType::Symlink, 0o777, file.size),
            },
        };
        let time = file_time();
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind,
            perm,
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            rdev: 0,
            blksize: BLOCK,
            flags: 0,
        }
    }

    fn look_up(&self, parent: INodeNo, name: &OsStr) -> Result<Option<FileAttr>, Errno> {
        let node = self.node(parent)?;
        let Some(name) = name.to_str() else {
            return Ok(None);
        };
        let Some(path) = child_path(&node, name) else {
            return Ok(None);
        };
        let entry = self.listing(&node)?.find(name);
        self.witness.note().files.insert(path);
        let Some(entry) = entry else {
            return Ok(None);
        };
        let ino = self.child(parent, &node, name, entry);
        let node = self.node(INodeNo(ino))?;
        Ok(Some(self.attributes(ino, &node.what)))
    }

    fn open_file(&self, ino: INodeNo) -> Result<u64, Errno> {
        let node = self.node(ino)?;
        let What::File(file) = &node.what else {
            return Err(Errno::EISDIR);
        };
        let place = node.path.as_ref().map_or("", RepoPath::as_str);
        let contents = Contents::open(&self.cas, &file.blob_id)
            .map_err(|error| self.failed(place, error))?;
        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        self.open.write().unwrap_or_else(PoisonError::into_inner).insert(handle, Arc::new(contents));
        Ok(handle)
    }

    fn read_open(&self, handle: FileHandle, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let file = {
            let open = self.open.read().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(open.get(&handle.0).ok_or(Errno::EBADF)?)
        };
        file.read(&self.cas, offset, size)
            .map_err(|error| self.failed("a file's contents", error))
    }

    fn link_target(&self, ino: INodeNo) -> Result<Vec<u8>, Errno> {
        let node = self.node(ino)?;
        match &node.what {
            What::File(file) if file.mode == FileMode::Symlink => self
                .cas
                .get_blob_bytes(&file.blob_id)
                .map_err(|error| self.failed("a link", error)),
            _ => Err(Errno::EINVAL),
        }
    }
}

fn child_path(node: &Node, name: &str) -> Option<RepoPath> {
    match &node.path {
        Some(above) => RepoPath::new(format!("{above}/{name}")).ok(),
        None => RepoPath::new(name).ok(),
    }
}

impl Filesystem for TreeFs {
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.look_up(parent, name) {
            Ok(Some(found)) => reply.entry(&FOREVER, &found, Generation(0)),
            Ok(None) => reply.error(Errno::ENOENT),
            Err(error) => reply.error(error),
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.node(ino) {
            Ok(node) => reply.attr(&FOREVER, &self.attributes(ino.0, &node.what)),
            Err(error) => reply.error(error),
        }
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        match self.link_target(ino) {
            Ok(target) => reply.data(&target),
            Err(error) => reply.error(error),
        }
    }

    fn open(&self, _: &Request, ino: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        match self.open_file(ino) {
            Ok(handle) => reply.opened(FileHandle(handle), FopenFlags::FOPEN_KEEP_CACHE),
            Err(error) => reply.error(error),
        }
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
        match self.read_open(handle, offset, size) {
            Ok(bytes) => reply.data(&bytes),
            Err(error) => reply.error(error),
        }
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
        self.open.write().unwrap_or_else(PoisonError::into_inner).remove(&handle.0);
        reply.ok();
    }

    fn opendir(&self, _: &Request, ino: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        match self.node(ino) {
            Ok(node) => {
                let place = node.path.as_ref().map(ToString::to_string).unwrap_or_default();
                self.witness.note().directories.insert(place);
                let keep = FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE;
                reply.opened(FileHandle(0), keep);
            }
            Err(error) => reply.error(error),
        }
    }

    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let found = self.node(ino).and_then(|node| Ok((self.listing(&node)?, node)));
        let (listing, node) = match found {
            Ok(found) => found,
            Err(error) => return reply.error(error),
        };
        let dots = [(ino.0, "."), (node.parent, "..")];
        let mut at = usize::try_from(offset).unwrap_or(usize::MAX);
        while at < dots.len() + listing.entries.len() {
            let (child, kind, name) = match dots.get(at) {
                Some((dot, name)) => (*dot, FileType::Directory, *name),
                None => {
                    let (name, entry) = &listing.entries[at - dots.len()];
                    (self.child(ino, &node, name, *entry), kind_of(entry), name.as_str())
                }
            };
            at += 1;
            if reply.add(INodeNo(child), at as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}
