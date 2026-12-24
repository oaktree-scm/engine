use crate::derived::{Derived, Made, Plan, Wanted, When};
use crate::tree::{DirEntry, DirectoryNode, FileEntry, TreeManifestEngine};
use crate::trigrams::{holds_all, trigrams};
use crate::{DerivationEngine, DeriveError};
use oaktree_core::{CanonicalReader, CanonicalWriter, CoreError, RepoPath};
use oaktree_crypto::{HashDomain, ObjectId, hash_domain};
use oaktree_storage::{DerivedSlot, ObjectKind};
use std::collections::{BTreeSet, HashMap};

const VERSION: u8 = 1;
const MOST_TRIGRAMS: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Below {
    Anything,
    Only(Vec<u32>),
}

impl Below {
    fn encode(&self) -> Vec<u8> {
        let mut w = CanonicalWriter::with_capacity(256);
        w.write_u8(VERSION);
        match self {
            Self::Anything => w.write_u8(0),
            Self::Only(held) => {
                w.write_u8(1);
                w.write_u32(held.len() as u32);
                held.iter().for_each(|one| w.write_u32(*one));
            }
        }
        w.into_vec()
    }

    fn decode(bytes: &[u8]) -> Result<Self, DeriveError> {
        let mut r = CanonicalReader::new(bytes)?;
        let below = match (r.read_u8()?, r.read_u8()?) {
            (VERSION, 0) => Self::Anything,
            (VERSION, 1) => {
                let count = r.read_count(MOST_TRIGRAMS)?;
                Self::Only((0..count).map(|_| r.read_u32()).collect::<Result<_, _>>()?)
            }
            _ => return Err(CoreError::Decode("unsupported path index".to_string()).into()),
        };
        r.ensure_finished()?;
        Ok(below)
    }
}

#[derive(Default)]
pub struct IndexStage {
    made: HashMap<ObjectId, Below>,
    pending: Vec<(ObjectKind, Vec<u8>)>,
}

impl crate::derived::Stage for IndexStage {
    fn take_pending(&mut self) -> Vec<(ObjectKind, Vec<u8>)> {
        std::mem::take(&mut self.pending)
    }
}

pub struct PathIndex;

impl Derived for PathIndex {
    const SLOT: DerivedSlot = DerivedSlot::PathIndex;
    const WHEN: When = When::AfterLanding;
    type Known = DirectoryNode;
    type Stage<'a> = IndexStage;

    fn stage(_: &DerivationEngine) -> Self::Stage<'_> {
        IndexStage::default()
    }

    fn after_landing(
        _: &DerivationEngine,
        _: Option<&ObjectId>,
        tree: &ObjectId,
        _: &ObjectId,
    ) -> Result<Vec<Wanted>, DeriveError> {
        Ok(vec![Wanted::plain(*tree)])
    }

    fn plan(
        engine: &DerivationEngine,
        wanted: &Wanted,
    ) -> Result<Plan<Self::Known>, DeriveError> {
        let known = TreeManifestEngine::load_dir(engine.cas(), &wanted.of)?;
        let needs = known.entries.values().filter_map(|entry| match entry {
            DirEntry::Subdir { tree_id } => Some(Wanted::plain(*tree_id)),
            DirEntry::File(_) => None,
        });
        Ok(Plan {
            needs: needs.collect(),
            known,
        })
    }

    fn make(
        engine: &DerivationEngine,
        stage: &mut Self::Stage<'_>,
        _: &Wanted,
        known: Self::Known,
        from: &[ObjectId],
    ) -> Result<Made, DeriveError> {
        let mut held: BTreeSet<u32> =
            known.entries.keys().flat_map(|name| trigrams(name.as_bytes())).collect();
        let mut anything = false;
        for id in from {
            let below = match stage.made.get(id) {
                Some(below) => below,
                None => &Below::decode(&engine.cas().get(id)?.data)?,
            };
            match below {
                Below::Anything => anything = true,
                Below::Only(more) => held.extend(more),
            }
            if anything || held.len() > MOST_TRIGRAMS {
                break;
            }
        }
        let below = if anything || held.len() > MOST_TRIGRAMS {
            Below::Anything
        } else {
            Below::Only(held.into_iter().collect())
        };
        let bytes = below.encode();
        let id = hash_domain(HashDomain::Derived, &bytes);
        if stage.made.insert(id, below).is_none() {
            stage.pending.push((ObjectKind::Derived, bytes));
        }
        Ok(Made::whole(id))
    }
}

impl DerivationEngine {
    pub fn find_paths(
        &self,
        changeset_id: &ObjectId,
        fragments: &[&str],
        most: usize,
        fits: &dyn Fn(&RepoPath) -> bool,
        enters: &dyn Fn(&RepoPath) -> bool,
    ) -> Result<Vec<(RepoPath, FileEntry)>, DeriveError> {
        let wanted: Vec<Vec<u32>> = fragments
            .iter()
            .flat_map(|fragment| fragment.split('/'))
            .map(|name| trigrams(name.as_bytes()))
            .filter(|wanted| !wanted.is_empty())
            .collect();
        let root = self.derive_tree_manifest(changeset_id)?;
        let mut found = Vec::new();
        let mut waiting: Vec<(Option<RepoPath>, ObjectId)> = vec![(None, root)];
        while let Some((directory, tree)) = waiting.pop() {
            if !wanted.is_empty() {
                let index = self.derive::<PathIndex>(Wanted::plain(tree))?;
                if let Below::Only(held) = Below::decode(&self.cas().get(&index)?.data)? {
                    let above = directory.as_ref().map(|path| trigrams(path.as_str().as_bytes()));
                    let possible = wanted.iter().all(|wanted| {
                        holds_all(&held, wanted)
                            || above.as_ref().is_some_and(|above| holds_all(above, wanted))
                    });
                    if !possible {
                        continue;
                    }
                }
            }
            let mut deeper = Vec::new();
            for (name, entry) in TreeManifestEngine::load_dir(self.cas(), &tree)?.entries {
                let path = match &directory {
                    Some(directory) => directory.join(&name)?,
                    None => RepoPath::new(&name)?,
                };
                match entry {
                    DirEntry::File(file) if fits(&path) => {
                        found.push((path, file));
                        if found.len() >= most {
                            return Ok(found);
                        }
                    }
                    DirEntry::Subdir { tree_id } if enters(&path) => {
                        deeper.push((Some(path), tree_id));
                    }
                    _ => {}
                }
            }
            waiting.extend(deeper.into_iter().rev());
        }
        Ok(found)
    }
}
