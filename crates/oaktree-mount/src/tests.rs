use crate::{TreeMount, write_tree};
use oaktree_core::{FileMode, FileMutation, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::TreeStager;
use oaktree_storage::{SegmentCas, SegmentCasConfig};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

pub type Any<T> = Result<T, Box<dyn std::error::Error>>;

pub fn tree(cas: &SegmentCas, files: &[(&str, &[u8], FileMode)]) -> Any<ObjectId> {
    let mut mutations = BTreeMap::new();
    for (path, bytes, mode) in files {
        let change = FileMutation::Upsert {
            blob_id: cas.put_blob_bytes(bytes)?,
            mode: *mode,
            size: bytes.len() as u64,
        };
        mutations.insert(RepoPath::new(path)?, change);
    }
    let mut stager = TreeStager::new(cas);
    let root = stager.apply(None, &mutations)?;
    cas.put_batch(&stager.take_pending())?;
    Ok(root)
}

fn big() -> Vec<u8> {
    (0u32..700_000).flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes()).collect()
}

fn sample(cas: &SegmentCas) -> Any<ObjectId> {
    let big = big();
    tree(
        cas,
        &[
            ("a.txt", b"first", FileMode::Regular),
            ("bin/run", b"#!/bin/sh\necho ran\n", FileMode::Executable),
            ("bin/again", b"run", FileMode::Symlink),
            ("deep/er/file", b"down here", FileMode::Regular),
            ("empty", b"", FileMode::Regular),
            ("large", &big, FileMode::Regular),
            ("secret/key", b"hidden", FileMode::Regular),
        ],
    )
}

pub fn names(at: &Path) -> Any<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(at)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

#[test]
fn a_mounted_tree_reads_like_the_files_and_tells_what_was_read() -> Any<()> {
    let dir = tempfile::tempdir()?;
    let cas = Arc::new(SegmentCas::open(dir.path().join("cas"), SegmentCasConfig::default())?);
    let root = sample(&cas)?;
    let at = dir.path().join("at");
    fs::create_dir(&at)?;
    let mount = TreeMount::start(cas, root, vec![RepoPath::new("secret")?], &at)?;

    assert_eq!(fs::read(at.join("a.txt"))?, b"first");
    assert_eq!(fs::read(at.join("large"))?, big());
    assert_eq!(fs::read(at.join("empty"))?, b"");
    assert_eq!(fs::read_link(at.join("bin/again"))?, Path::new("run"));
    let ran = std::process::Command::new(at.join("bin/again")).output()?;
    assert_eq!(ran.stdout, b"ran\n");
    assert!(!at.join("bin/missing").exists());
    assert!(!at.join("secret/key").exists());
    assert!(fs::write(at.join("a.txt"), "changed").is_err());
    let before = mount.seen();
    assert!(before.directories.is_empty());
    assert_eq!(names(&at)?, ["a.txt", "bin", "deep", "empty", "large"]);
    assert_eq!(names(&at.join("deep"))?, ["er"]);

    let seen = mount.seen();
    mount.stop()?;
    let files: Vec<&str> = seen.files.iter().map(RepoPath::as_str).collect();
    assert_eq!(
        files,
        [
            "a.txt", "bin", "bin/again", "bin/missing", "bin/run", "deep", "empty", "large",
            "secret"
        ]
    );
    assert_eq!(seen.directories.iter().map(String::as_str).collect::<Vec<_>>(), ["", "deep"]);
    assert_eq!(seen.trouble, None);
    assert!(names(&at)?.is_empty());
    Ok(())
}

#[test]
fn a_written_tree_matches_and_leaves_hidden_paths_out() -> Any<()> {
    let dir = tempfile::tempdir()?;
    let cas = SegmentCas::open(dir.path().join("cas"), SegmentCasConfig::default())?;
    let root = sample(&cas)?;
    let at = dir.path().join("at");
    write_tree(&cas, &root, &[RepoPath::new("secret")?], &at)?;
    assert_eq!(names(&at)?, ["a.txt", "bin", "deep", "empty", "large"]);
    assert_eq!(fs::read(at.join("large"))?, big());
    assert_eq!(fs::read_to_string(at.join("bin/again"))?, "#!/bin/sh\necho ran\n");
    Ok(())
}
