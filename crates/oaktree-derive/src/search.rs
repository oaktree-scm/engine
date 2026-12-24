use crate::derived::{Derived, Made, Plan, Wanted, When};
use crate::tree::{DirEntry, FileEntry, TreeManifestEngine, View, directories_changed};
use crate::trigrams::{Filter, trigrams};
use crate::{DerivationEngine, DeriveError};
use oaktree_core::diff::{line_text, split_lines_bytes};
use oaktree_core::{CanonicalReader, CanonicalWriter, CoreError, RepoPath};
use oaktree_crypto::{HashDomain, ObjectId, hash_domain};
use oaktree_storage::{DerivedSlot, ObjectKind, StorageError};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

const LARGEST_SEARCHED: u64 = 8 * 1024 * 1024;
const DIRECTORIES_AT_ONCE: usize = 128;
const FILES_AT_ONCE: usize = 256;
const VERSION: u8 = 1;
const MOST_FILES: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeSearchHit {
    pub path: RepoPath,
    pub line_number: usize,
    pub column: usize,
    pub line_text: String,
}

enum FileIndex {
    Text(Filter),
    NotText,
    OutOfReach,
}

pub struct ContentIndex;

fn index_file(engine: &DerivationEngine, file: &FileEntry) -> Result<FileIndex, DeriveError> {
    if file.size > LARGEST_SEARCHED {
        return Ok(FileIndex::NotText);
    }
    match engine.cas().get_blob_bytes(&file.blob_id) {
        Ok(text) if text.contains(&0) => Ok(FileIndex::NotText),
        Ok(text) => Ok(FileIndex::Text(Filter::of(&text))),
        Err(StorageError::NotFound(_)) => Ok(FileIndex::OutOfReach),
        Err(other) => Err(other.into()),
    }
}

fn files_in(engine: &DerivationEngine, tree: &ObjectId) -> Result<Vec<(String, FileEntry)>, DeriveError> {
    let held = TreeManifestEngine::load_dir(engine.cas(), tree)?.entries;
    Ok(held
        .into_iter()
        .filter_map(|(name, entry)| match entry {
            DirEntry::File(file) => Some((name, file)),
            DirEntry::Subdir { .. } => None,
        })
        .collect())
}

impl Derived for ContentIndex {
    const SLOT: DerivedSlot = DerivedSlot::ContentIndex;
    const WHEN: When = When::AfterLanding;
    type Known = Vec<FileEntry>;
    type Stage<'a> = Vec<(ObjectKind, Vec<u8>)>;

    fn stage(_: &DerivationEngine) -> Self::Stage<'_> {
        Vec::new()
    }

    fn after_landing(
        engine: &DerivationEngine,
        before: Option<&ObjectId>,
        tree: &ObjectId,
        _: &ObjectId,
    ) -> Result<Vec<Wanted>, DeriveError> {
        let changed = directories_changed(engine.cas(), before, tree)?;
        Ok(changed.into_iter().map(Wanted::plain).collect())
    }

    fn plan(
        engine: &DerivationEngine,
        wanted: &Wanted,
    ) -> Result<Plan<Self::Known>, DeriveError> {
        let files = files_in(engine, &wanted.of)?;
        Ok(Plan {
            known: files.into_iter().map(|(_, file)| file).collect(),
            needs: Vec::new(),
        })
    }

    fn make(
        engine: &DerivationEngine,
        stage: &mut Self::Stage<'_>,
        _: &Wanted,
        files: Self::Known,
        _: &[ObjectId],
    ) -> Result<Made, DeriveError> {
        let mut w = CanonicalWriter::with_capacity(1024);
        w.write_u8(VERSION);
        w.write_u32(files.len() as u32);
        for part in files.chunks(FILES_AT_ONCE) {
            let searched = part.iter().filter(|file| file.size <= LARGEST_SEARCHED);
            let blobs: Vec<ObjectId> = searched.map(|file| file.blob_id).collect();
            engine.cas().bring_blobs(&blobs)?;
            let indexed: Vec<FileIndex> =
                part.par_iter().map(|file| index_file(engine, file)).collect::<Result<_, _>>()?;
            for index in indexed {
                match index {
                    FileIndex::OutOfReach => w.write_u8(0),
                    FileIndex::NotText => w.write_u8(1),
                    FileIndex::Text(filter) => {
                        w.write_u8(2);
                        filter.write(&mut w);
                    }
                }
            }
        }
        let bytes = w.into_vec();
        let id = hash_domain(HashDomain::Derived, &bytes);
        stage.push((ObjectKind::Derived, bytes));
        Ok(Made::whole(id))
    }
}

fn read_index(bytes: &[u8]) -> Result<Vec<FileIndex>, DeriveError> {
    let mut r = CanonicalReader::new(bytes)?;
    if r.read_u8()? != VERSION {
        return Err(CoreError::Decode("unsupported content index version".to_string()).into());
    }
    let count = r.read_count(MOST_FILES)?;
    let mut files = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        files.push(match r.read_u8()? {
            0 => FileIndex::OutOfReach,
            1 => FileIndex::NotText,
            2 => FileIndex::Text(Filter::read(&mut r)?),
            tag => {
                return Err(CoreError::Decode(format!("invalid content index tag: {tag}")).into());
            }
        });
    }
    r.ensure_finished()?;
    Ok(files)
}

struct Search<'a> {
    lowered: String,
    most: usize,
    hits: Vec<CodeSearchHit>,
    readable: &'a dyn Fn(&RepoPath) -> bool,
}

impl Search<'_> {
    fn read(&mut self, path: &RepoPath, text: &[u8]) {
        for (index, line) in split_lines_bytes(text).into_iter().enumerate() {
            let Ok(line) = std::str::from_utf8(line_text(line)) else {
                continue;
            };
            if let Some(column) = line.to_ascii_lowercase().find(&self.lowered) {
                self.hits.push(CodeSearchHit {
                    path: path.clone(),
                    line_number: index + 1,
                    column: column + 1,
                    line_text: line.to_string(),
                });
                if self.hits.len() >= self.most {
                    return;
                }
            }
        }
    }
}

impl DerivationEngine {
    pub fn search_code(
        &self,
        changeset_id: &ObjectId,
        query: &str,
        view: &View<'_>,
        max_hits: usize,
        readable: &dyn Fn(&RepoPath) -> bool,
    ) -> Result<Vec<CodeSearchHit>, DeriveError> {
        let mut search = Search {
            lowered: query.to_ascii_lowercase(),
            most: max_hits,
            hits: Vec::new(),
            readable,
        };
        if query.is_empty() || max_hits == 0 {
            return Ok(search.hits);
        }
        let wanted = trigrams(query.as_bytes());
        let root = self.derive_tree_manifest(changeset_id)?;
        let directories = TreeManifestEngine::directories(self.cas(), &root, view)?;
        for part in directories.chunks(DIRECTORIES_AT_ONCE) {
            let ids: Vec<Wanted> = part.iter().map(|(_, tree)| Wanted::plain(*tree)).collect();
            let indexes = self.derive_each::<ContentIndex>(&ids)?;
            self.cas().bring(&indexes)?;
            for ((directory, tree), index) in part.iter().zip(&indexes) {
                let index = read_index(&self.cas().get(index)?.data)?;
                let mut likely: Vec<(RepoPath, ObjectId)> = Vec::new();
                for ((name, file), index) in files_in(self, tree)?.into_iter().zip(index) {
                    let worth_reading = match index {
                        FileIndex::NotText => false,
                        FileIndex::OutOfReach => true,
                        FileIndex::Text(filter) => filter.may_hold(&wanted),
                    };
                    if worth_reading {
                        let path = match directory {
                            Some(directory) => directory.join(&name)?,
                            None => RepoPath::new(&name)?,
                        };
                        if view.shows(&path) && (search.readable)(&path) {
                            likely.push((path, file.blob_id));
                        }
                    }
                }
                for part in likely.chunks(FILES_AT_ONCE) {
                    let blobs: Vec<ObjectId> = part.iter().map(|(_, blob)| *blob).collect();
                    self.cas().bring_blobs(&blobs)?;
                    for (path, blob) in part {
                        search.read(path, &self.cas().get_blob_bytes(blob)?);
                        if search.hits.len() >= max_hits {
                            return Ok(search.hits);
                        }
                    }
                }
            }
        }
        Ok(search.hits)
    }
}
