use crate::derived::{Derived, Made, Plan, Wanted, When};
use crate::tree::{DirEntry, FileEntry, TreeDiffChange, TreeManifestEngine, TreeStager};
use crate::{DerivationEngine, DeriveError};
use oaktree_core::diff::split_lines_bytes;
use oaktree_core::{Changeset, FileMutation, RepoPath};
use oaktree_crypto::{HashDomain, ObjectId, hash_domain};
use oaktree_storage::{DerivedSlot, ObjectKind, StorageError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};

const LARGEST_COMPARED: u64 = 1024 * 1024;
const MOST_COMPARISONS: usize = 20_000;
const MOST_NEIGHBOURS: usize = 200;
const LEAST_ALIKE: u64 = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copied {
    pub source: RepoPath,
    pub percent_same: u8,
    pub moved: bool,
}

pub type Copies = BTreeMap<RepoPath, Copied>;

struct Lines {
    held: HashMap<u64, u64>,
    bytes: u64,
}

impl Lines {
    fn of(text: &[u8]) -> Self {
        let mut held = HashMap::new();
        for line in split_lines_bytes(text) {
            let mut hasher = DefaultHasher::new();
            line.hash(&mut hasher);
            *held.entry(hasher.finish()).or_insert(0) += line.len() as u64;
        }
        Self {
            held,
            bytes: text.len() as u64,
        }
    }

    fn percent_same(&self, other: &Self) -> u64 {
        let shared: u64 = self
            .held
            .iter()
            .filter_map(|(line, bytes)| other.held.get(line).map(|more| bytes.min(more)))
            .sum();
        shared * 100 / self.bytes.max(other.bytes).max(1)
    }
}

struct Comparer<'a> {
    stager: &'a TreeStager<'a>,
    read: HashMap<ObjectId, Option<Lines>>,
}

impl Comparer<'_> {
    fn load(&mut self, file: &FileEntry) -> Result<(), DeriveError> {
        if self.read.contains_key(&file.blob_id) {
            return Ok(());
        }
        let lines = if file.size > LARGEST_COMPARED {
            None
        } else {
            match self.stager.blob_bytes(&file.blob_id) {
                Ok(text) => (!text.contains(&0)).then(|| Lines::of(&text)),
                Err(DeriveError::Storage(StorageError::NotFound(_))) => None,
                Err(other) => return Err(other),
            }
        };
        self.read.insert(file.blob_id, lines);
        Ok(())
    }

    fn percent_same(&mut self, old: &FileEntry, new: &FileEntry) -> Result<u64, DeriveError> {
        if old.blob_id == new.blob_id {
            return Ok(100);
        }
        let (small, large) = (old.size.min(new.size), old.size.max(new.size));
        if small * 100 < large * LEAST_ALIKE {
            return Ok(0);
        }
        self.load(old)?;
        self.load(new)?;
        Ok(match (&self.read[&old.blob_id], &self.read[&new.blob_id]) {
            (Some(old), Some(new)) => old.percent_same(new).min(99),
            _ => 0,
        })
    }
}

pub fn find_copies(
    stager: &TreeStager<'_>,
    old_root: Option<&ObjectId>,
    changes: &BTreeMap<RepoPath, TreeDiffChange>,
    said: &dyn Fn(&RepoPath) -> Option<RepoPath>,
) -> Result<Copies, DeriveError> {
    let mut sources: BTreeMap<RepoPath, (FileEntry, bool)> = BTreeMap::new();
    let mut added: Vec<(&RepoPath, &FileEntry)> = Vec::new();
    for (path, change) in changes {
        match change {
            TreeDiffChange::Added(file) if file.size > 0 => added.push((path, file)),
            TreeDiffChange::Added(_) => {}
            TreeDiffChange::Deleted(old) => drop(sources.insert(path.clone(), (*old, true))),
            TreeDiffChange::Modified { old, .. } => {
                sources.insert(path.clone(), (*old, false));
            }
        }
    }
    let mut copies = Copies::new();
    if added.is_empty() || old_root.is_none() {
        return Ok(copies);
    }
    let homes: BTreeSet<Option<RepoPath>> = added.iter().map(|(path, _)| path.parent()).collect();
    let mut neighbours = 0;
    for home in homes {
        let tree = match &home {
            None => old_root.copied(),
            Some(home) => match stager.entry_at(old_root, home.as_str())? {
                Some(DirEntry::Subdir { tree_id }) => Some(tree_id),
                _ => None,
            },
        };
        let Some(tree) = tree else {
            continue;
        };
        for (name, entry) in &stager.directory(&tree)?.entries {
            if let DirEntry::File(file) = entry
                && neighbours < MOST_NEIGHBOURS
            {
                let path = match &home {
                    Some(home) => home.join(name)?,
                    None => RepoPath::new(name)?,
                };
                sources.entry(path).or_insert_with(|| {
                    neighbours += 1;
                    (*file, false)
                });
            }
        }
    }
    let mut identical: HashMap<ObjectId, &RepoPath> = HashMap::new();
    for (path, (file, gone)) in &sources {
        if *gone {
            identical.insert(file.blob_id, path);
        } else {
            identical.entry(file.blob_id).or_insert(path);
        }
    }
    let mut comparer = Comparer {
        stager,
        read: HashMap::new(),
    };
    let mut comparisons = 0;
    for (path, file) in added {
        let mut best: Option<(u64, bool, RepoPath)> = None;
        if let Some(source) = said(path) {
            if let Some(old) = stager.file_at(old_root, &source)? {
                let gone = sources.get(&source).is_some_and(|(_, gone)| *gone);
                best = Some((comparer.percent_same(&old, file)?, gone, source));
            }
        } else if let Some(source) = identical.get(&file.blob_id) {
            best = Some((100, sources[*source].1, (*source).clone()));
        } else if comparisons + sources.len() <= MOST_COMPARISONS {
            for (source, (old, gone)) in &sources {
                comparisons += 1;
                let same = comparer.percent_same(old, file)?;
                let better = best.as_ref().is_none_or(|(most, moved, _)| (same, *gone) > (*most, *moved));
                if same >= LEAST_ALIKE && better {
                    best = Some((same, *gone, source.clone()));
                }
            }
        }
        if let Some((same, moved, source)) = best {
            let copied = Copied {
                source,
                percent_same: same as u8,
                moved,
            };
            copies.insert(path.clone(), copied);
        }
    }
    Ok(copies)
}

pub fn said_by(change: &Changeset) -> impl Fn(&RepoPath) -> Option<RepoPath> + '_ {
    |path| match change.mutations.get(path) {
        Some(FileMutation::Copy { source, .. }) => Some(source.clone()),
        _ => None,
    }
}

pub struct CopiesOf;

impl Derived for CopiesOf {
    const SLOT: DerivedSlot = DerivedSlot::Copies;
    const WHEN: When = When::OnDemand;
    type Known = Changeset;
    type Stage<'a> = Vec<(ObjectKind, Vec<u8>)>;

    fn stage(_: &DerivationEngine) -> Self::Stage<'_> {
        Vec::new()
    }

    fn plan(
        engine: &DerivationEngine,
        wanted: &Wanted,
    ) -> Result<Plan<Self::Known>, DeriveError> {
        Ok(Plan {
            known: engine.cas().get_changeset(&wanted.of)?,
            needs: Vec::new(),
        })
    }

    fn make(
        engine: &DerivationEngine,
        stage: &mut Self::Stage<'_>,
        wanted: &Wanted,
        change: Self::Known,
        _: &[ObjectId],
    ) -> Result<Made, DeriveError> {
        let before = match change.parents.first() {
            Some(parent) => Some(engine.derive_tree_manifest(parent)?),
            None => None,
        };
        let after = engine.derive_tree_manifest(&wanted.of)?;
        let changes = TreeManifestEngine::diff_trees(engine.cas(), before.as_ref(), Some(&after))?;
        let stager = TreeStager::new(engine.cas());
        let copies = find_copies(&stager, before.as_ref(), &changes, &said_by(&change))?;
        let bytes = serde_json::to_vec(&copies)?;
        let id = hash_domain(HashDomain::Derived, &bytes);
        stage.push((ObjectKind::Derived, bytes));
        Ok(Made::whole(id))
    }
}

impl DerivationEngine {
    pub fn copies_of(&self, change: &ObjectId) -> Result<Copies, DeriveError> {
        let id = self.derive::<CopiesOf>(Wanted::plain(*change))?;
        Ok(serde_json::from_slice(&self.cas().get(&id)?.data)?)
    }
}
