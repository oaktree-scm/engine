use crate::{MountError, file_time};
use oaktree_core::{FileMode, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::{TreeManifestEngine, View};
use oaktree_storage::SegmentCas;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::io;
use std::path::{Path, PathBuf};

const TOGETHER: usize = 512;

pub fn make_room(root: &Path, path: &RepoPath) -> io::Result<PathBuf> {
    let mut place = root.to_path_buf();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        place.push(part);
        let is_last = parts.peek().is_none();
        let is_folder = match fs::symlink_metadata(&place) {
            Ok(found) => Some(found.is_dir()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        match is_folder {
            Some(true) if is_last => fs::remove_dir_all(&place)?,
            Some(false) => fs::remove_file(&place)?,
            _ => {}
        }
        if !is_last && is_folder != Some(true) {
            fs::create_dir(&place)?;
        }
    }
    Ok(place)
}

pub fn write_tree(
    cas: &SegmentCas,
    tree: &ObjectId,
    hidden: &[RepoPath],
    into: &Path,
) -> Result<u64, MountError> {
    let view = View {
        hidden,
        ..View::default()
    };
    let files: Vec<_> = TreeManifestEngine::enumerate(cas, tree, &view)?.into_iter().collect();
    let mut made = BTreeSet::new();
    let mut total = 0;
    for some in files.chunks(TOGETHER) {
        cas.bring_blobs(&some.iter().map(|(_, file)| file.blob_id).collect::<Vec<_>>())?;
        for (path, file) in some {
            let place = into.join(path.as_str());
            if let Some(above) = place.parent()
                && made.insert(above.to_path_buf())
            {
                fs::create_dir_all(above)?;
            }
            if file.mode == FileMode::Symlink {
                symlink(OsStr::from_bytes(&cas.get_blob_bytes(&file.blob_id)?), &place)?;
                continue;
            }
            let mut to = File::options().write(true).create_new(true).open(&place)?;
            total += cas.copy_blob(&file.blob_id, &mut to)?;
            let mode = if file.mode == FileMode::Executable { 0o755 } else { 0o644 };
            to.set_permissions(Permissions::from_mode(mode))?;
            to.set_modified(file_time())?;
        }
    }
    Ok(total)
}
