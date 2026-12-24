pub mod ancestry;
pub mod blame;
pub mod copies;
pub mod derived;
pub mod path_history;
pub mod path_index;
pub mod search;
pub mod tree;
pub mod trigrams;

use std::collections::{BinaryHeap, HashSet};
use std::sync::Arc;
use oaktree_core::RepoPath;
use oaktree_crypto::ObjectId;
use oaktree_storage::{DerivedSlot, MvccCatalog, Position, SegmentCas, StorageError};

use ancestry::{Ancestry, AncestryCache};
use path_history::HistoryOf;
use tree::TreeOf;
pub use blame::{BlameArtifact, BlameSpan};
pub use copies::{Copied, Copies, find_copies, said_by};
use derived::{UnderWay, Wanted};
pub use search::CodeSearchHit;
pub use tree::{
    DerivedRecord, DirEntry, DirectoryNode, FileEntry, TreeDiffChange, TreeManifestEngine, TreeStager, View,
};

#[derive(Debug, thiserror::Error)]
pub enum DeriveError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("core error: {0}")]
    Core(#[from] oaktree_core::CoreError),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("a file and a directory cannot share a path: {0:?}")]
    PathCollision(Vec<RepoPath>),
    #[error("path not found at revision: {0}")]
    PathNotFound(String),
}

pub struct NewestFirst<'a> {
    engine: &'a DerivationEngine,
    waiting: BinaryHeap<(u64, ObjectId)>,
    seen: HashSet<ObjectId>,
}

impl NewestFirst<'_> {
    fn go_through(&mut self, places: &[ObjectId]) -> Result<(), DeriveError> {
        for id in places {
            if self.seen.insert(*id) {
                self.waiting.push((self.engine.position(id)?.depth, *id));
            }
        }
        Ok(())
    }

    pub fn advance(&mut self) -> Result<Option<ObjectId>, DeriveError> {
        let Some((_, id)) = self.waiting.pop() else {
            return Ok(None);
        };
        self.go_through(&self.engine.position(&id)?.parents)?;
        Ok(Some(id))
    }

    pub fn advance_past(&mut self, known: &ObjectId) -> Result<Option<ObjectId>, DeriveError> {
        while let Some((_, id)) = self.waiting.pop() {
            if !self.engine.is_ancestor(&id, known)? {
                self.go_through(&self.engine.position(&id)?.parents)?;
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    pub fn waiting(&self) -> impl Iterator<Item = &ObjectId> {
        self.waiting.iter().map(|(_, id)| id)
    }
}

pub struct DerivationEngine {
    cas: Arc<SegmentCas>,
    catalog: Arc<MvccCatalog>,
    ancestry: AncestryCache,
    under_way: UnderWay,
}

impl DerivationEngine {
    pub fn new(cas: Arc<SegmentCas>, catalog: Arc<MvccCatalog>) -> Self {
        Self {
            cas,
            catalog,
            ancestry: AncestryCache::default(),
            under_way: UnderWay::default(),
        }
    }

    pub fn cas(&self) -> &Arc<SegmentCas> {
        &self.cas
    }

    pub fn catalog(&self) -> &Arc<MvccCatalog> {
        &self.catalog
    }

    pub fn derive_tree_manifest(&self, changeset_id: &ObjectId) -> Result<ObjectId, DeriveError> {
        self.derive::<TreeOf>(Wanted::plain(*changeset_id))
    }

    pub fn known_tree(&self, change: &ObjectId) -> Result<Option<ObjectId>, DeriveError> {
        Ok(self
            .catalog
            .get_derived(DerivedSlot::TreeManifest, change, "")?)
    }

    pub fn record_tree(&self, change: &ObjectId, tree: &ObjectId) -> Result<(), DeriveError> {
        Ok(self
            .catalog
            .put_derived(DerivedSlot::TreeManifest, change, "", tree)?)
    }

    pub fn learn(&self, mut positions: Vec<Position>) -> Result<(), DeriveError> {
        positions.sort_by_key(|position| std::cmp::Reverse(position.depth));
        self.ancestry().learn(positions)
    }

    fn ancestry(&self) -> Ancestry<'_> {
        Ancestry {
            cas: &self.cas,
            catalog: &self.catalog,
            cache: &self.ancestry,
        }
    }

    pub fn is_ancestor(&self, older: &ObjectId, newer: &ObjectId) -> Result<bool, DeriveError> {
        self.ancestry().is_ancestor(older, newer)
    }

    pub fn position(&self, change: &ObjectId) -> Result<Position, DeriveError> {
        self.ancestry().position(change)
    }

    pub fn depth_above(&self, parents: &[ObjectId]) -> Result<u64, DeriveError> {
        let mut depth = 0;
        for parent in parents {
            depth = depth.max(self.position(parent)?.depth.saturating_add(1));
        }
        Ok(depth)
    }

    pub fn ahead_of(
        &self,
        head: &ObjectId,
        behind: &[ObjectId],
    ) -> Result<Vec<ObjectId>, DeriveError> {
        let mut found = Vec::new();
        let mut seen = HashSet::from([*head]);
        let mut waiting = vec![*head];
        'next: while let Some(id) = waiting.pop() {
            for tip in behind {
                if self.is_ancestor(&id, tip)? {
                    continue 'next;
                }
            }
            let position = self.position(&id)?;
            waiting.extend(position.parents.into_iter().filter(|parent| seen.insert(*parent)));
            found.push((position.depth, id));
        }
        found.sort_unstable();
        Ok(found.into_iter().map(|(_, id)| id).collect())
    }

    pub fn newest_first(&self, places: &[ObjectId]) -> Result<NewestFirst<'_>, DeriveError> {
        let mut walk = NewestFirst {
            engine: self,
            waiting: BinaryHeap::new(),
            seen: HashSet::new(),
        };
        walk.go_through(places)?;
        Ok(walk)
    }

    pub fn merge_bases(
        &self,
        left: &ObjectId,
        right: &ObjectId,
    ) -> Result<Vec<ObjectId>, DeriveError> {
        self.ancestry().merge_bases(left, right)
    }

    pub fn last_touched(
        &self,
        changeset_id: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<ObjectId>, DeriveError> {
        if self.cas.upstream().server().is_some() {
            return path_history::find_last_touch(&self.cas, changeset_id, path);
        }
        let root = self.derive::<HistoryOf>(Wanted::plain(*changeset_id))?;
        path_history::last_touched(&self.cas, &root, path)
    }

    pub fn log_for_path(
        &self,
        tip_changeset: &ObjectId,
        path: &RepoPath,
        limit: usize,
        follow: &dyn Fn(&RepoPath) -> bool,
    ) -> Result<Vec<ObjectId>, DeriveError> {
        path_history::walk_path_log(self, tip_changeset, path, limit, follow)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use oaktree_core::{Changeset, FileMode, FileMutation};
    use oaktree_storage::SegmentCasConfig;
    use smallvec::smallvec;

    fn setup_engine(tag: &str) -> Result<(std::path::PathBuf, Arc<DerivationEngine>), DeriveError> {
        let mut rnd = [0u8; 8];
        let _ = oaktree_crypto::fill_random(&mut rnd);
        let dir = std::env::temp_dir().join(format!(
            "oaktree_derive_{tag}_{:016x}",
            u64::from_le_bytes(rnd)
        ));
        std::fs::create_dir_all(&dir).map_err(StorageError::Io)?;
        let cas = Arc::new(SegmentCas::open(dir.join("cas"), SegmentCasConfig::default())?);
        let catalog = Arc::new(MvccCatalog::open(dir.join("catalog.redb"))?);
        Ok((dir, Arc::new(DerivationEngine::new(cas, catalog))))
    }

    #[test]
    fn incremental_tree_blame_path_log_and_trigram_search() -> Result<(), DeriveError> {
        let (dir, engine) = setup_engine("full")?;
        let b1 = engine.cas().put_blob_bytes(b"line1\nline2\nline3\n")?;
        let b_other = engine.cas().put_blob_bytes(b"pub fn untouched_needle() {}\n")?;

        let mut m1 = BTreeMap::new();
        m1.insert(
            RepoPath::new("src/lib.rs")?,
            FileMutation::Upsert {
                blob_id: b1,
                mode: FileMode::Regular,
                size: 18,
            },
        );
        m1.insert(
            RepoPath::new("other/mod.rs")?,
            FileMutation::Upsert {
                blob_id: b_other,
                mode: FileMode::Regular,
                size: 29,
            },
        );
        let cs1 = Changeset {
            depth: 0,
            parents: Default::default(),
            author: "alice".to_string(),
            author_key_id: [0u8; 16],
            timestamp_ns: 1000,
            message: "c1".to_string(),
            metadata: BTreeMap::new(),
            mutations: m1,
            signature: None,
        };
        let id1 = engine.cas().put_changeset(&cs1)?;

        let b2 = engine
            .cas()
            .put_blob_bytes(b"line1\ninserted_by_bob\nline2\nline3\n")?;
        let mut m2 = BTreeMap::new();
        m2.insert(
            RepoPath::new("src/lib.rs")?,
            FileMutation::Upsert {
                blob_id: b2,
                mode: FileMode::Regular,
                size: 34,
            },
        );
        let cs2 = Changeset {
            depth: 1,
            parents: smallvec![id1],
            author: "bob".to_string(),
            author_key_id: [0u8; 16],
            timestamp_ns: 2000,
            message: "c2".to_string(),
            metadata: BTreeMap::new(),
            mutations: m2,
            signature: None,
        };
        let id2 = engine.cas().put_changeset(&cs2)?;

        let t1 = engine.derive_tree_manifest(&id1)?;
        let t2 = engine.derive_tree_manifest(&id2)?;
        let d1 = TreeManifestEngine::load_dir(engine.cas(), &t1)?;
        let d2 = TreeManifestEngine::load_dir(engine.cas(), &t2)?;
        assert_eq!(d1.entries.get("other"), d2.entries.get("other"));

        let blame = engine.derive_blame(&id2, &RepoPath::new("src/lib.rs")?)?;
        assert_eq!(blame.total_lines, 4);
        assert_eq!(blame.spans.len(), 3);
        assert_eq!(blame.spans[0].author, "alice");
        assert_eq!(blame.spans[1].author, "bob");
        assert_eq!(blame.spans[2].author, "alice");

        let other_log = engine.log_for_path(&id2, &RepoPath::new("other/mod.rs")?, 10, &|_| false)?;
        assert_eq!(other_log, vec![id1]);

        let hits = engine.search_code(&id2, "untouched_needle", &View::default(), 10, &|_| true)?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path.as_str(), "other/mod.rs");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn a_history_of_5000_changes_is_derived_without_recursion() -> Result<(), DeriveError> {
        let (dir, engine) = setup_engine("deep5000")?;
        let path_a = RepoPath::new("src/hot.rs")?;
        let path_b = RepoPath::new("src/cold.rs")?;
        let cold_blob = engine.cas().put_blob_bytes(b"pub fn cold() -> u32 { 42 }\n")?;

        let mut prev: Option<ObjectId> = None;
        let mut tip_id = ObjectId::ZERO;
        for i in 0..5_000u32 {
            let content = format!("pub fn hot() -> u32 {{ {i} }}\n");
            let blob = engine.cas().put_blob_bytes(content.as_bytes())?;
            let mut mutations = BTreeMap::new();
            mutations.insert(
                path_a.clone(),
                FileMutation::Upsert {
                    blob_id: blob,
                    mode: FileMode::Regular,
                    size: content.len() as u64,
                },
            );
            if i == 0 {
                mutations.insert(
                    path_b.clone(),
                    FileMutation::Upsert {
                        blob_id: cold_blob,
                        mode: FileMode::Regular,
                        size: 28,
                    },
                );
            }
            let cs = Changeset {
                depth: u64::from(i),
                parents: prev.into_iter().collect(),
                author: "swarm-bot".to_string(),
                author_key_id: [0u8; 16],
                timestamp_ns: i64::from(i) * 1000,
                message: format!("iter-{i}"),
                metadata: BTreeMap::new(),
                mutations,
                signature: None,
            };
            let cid = engine.cas().put_changeset(&cs)?;
            prev = Some(cid);
            tip_id = cid;
        }

        let root_tree = engine.derive_tree_manifest(&tip_id)?;
        assert!(TreeManifestEngine::lookup_path(engine.cas(), &root_tree, &path_a)?.is_some());
        assert_eq!(engine.last_touched(&tip_id, &path_a)?, Some(tip_id));
        let blame = engine.derive_blame(&tip_id, &path_a)?;
        assert_eq!(blame.total_lines, 1);
        assert_eq!(blame.spans[0].origin_changeset, tip_id);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}

