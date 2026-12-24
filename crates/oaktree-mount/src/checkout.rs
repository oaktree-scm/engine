use crate::{MountError, file_time};
use oaktree_core::{FileMode, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::{TreeManifestEngine, View};
use oaktree_storage::SegmentCas;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

const TOGETHER: usize = 512;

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
            let mut outcome: io::Result<()> = Ok(());
            total += cas.read_blob(&file.blob_id, &mut |bytes| {
                if outcome.is_ok() {
                    outcome = to.write_all(bytes);
                }
            })?;
            outcome?;
            let mode = if file.mode == FileMode::Executable { 0o755 } else { 0o644 };
            to.set_permissions(Permissions::from_mode(mode))?;
            to.set_modified(file_time())?;
        }
    }
    Ok(total)
}
