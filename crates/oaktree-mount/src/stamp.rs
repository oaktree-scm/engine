use oaktree_core::FileMode;
use serde::{Deserialize, Serialize};
use std::fs::{self, Metadata};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub mtime_ns: i128,
    pub ctime_ns: i128,
    pub size: u64,
    pub ino: u64,
    pub mode: FileMode,
}

fn join_time(seconds: i64, nanos: i64) -> i128 {
    i128::from(seconds) * 1_000_000_000 + i128::from(nanos)
}

impl FileStamp {
    pub fn of(meta: &Metadata) -> Option<Self> {
        let kind = meta.file_type();
        let mode = if kind.is_symlink() {
            FileMode::Symlink
        } else if !kind.is_file() {
            return None;
        } else if meta.permissions().mode() & 0o111 != 0 {
            FileMode::Executable
        } else {
            FileMode::Regular
        };
        Some(Self {
            mtime_ns: join_time(meta.mtime(), meta.mtime_nsec()),
            ctime_ns: join_time(meta.ctime(), meta.ctime_nsec()),
            size: meta.len(),
            ino: meta.ino(),
            mode,
        })
    }

    pub fn is_only_renamed(&self, before: &Self) -> bool {
        Self {
            ctime_ns: before.ctime_ns,
            ..*self
        } == *before
    }

    pub fn at(path: &Path) -> Option<Self> {
        fs::symlink_metadata(path).ok().and_then(|meta| Self::of(&meta))
    }
}
