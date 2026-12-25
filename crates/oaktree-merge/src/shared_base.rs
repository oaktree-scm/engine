use crate::MergeError;
use crate::three_way::{
    ConflictedEntry, EntryMerge, MergeOptions, MergeOutcome, PathConflict, ThreeWayMerger,
    merge_entry,
};
use oaktree_core::RepoPath;
use oaktree_crypto::ObjectId;
use oaktree_derive::{DerivationEngine, TreeDiffChange, TreeManifestEngine, TreeStager};
use std::collections::{BTreeSet, HashMap};

const DEEPEST_EARLIER_MERGE: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct SharedBase {
    pub tree: Option<ObjectId>,
    unsettled: BTreeSet<RepoPath>,
}

pub fn is_at_or_under(places: &BTreeSet<RepoPath>, path: &RepoPath) -> bool {
    if places.is_empty() {
        return false;
    }
    let mut place = Some(path.clone());
    while let Some(here) = place {
        if places.contains(&here) {
            return true;
        }
        place = here.parent();
    }
    false
}

impl SharedBase {
    pub fn known(tree: Option<ObjectId>) -> Self {
        Self {
            tree,
            unsettled: BTreeSet::new(),
        }
    }

    pub fn of(
        engine: &DerivationEngine,
        stager: &mut TreeStager<'_>,
        bases: &[ObjectId],
    ) -> Result<Self, MergeError> {
        Search {
            engine,
            stager,
            found: HashMap::new(),
        }
        .merge(bases, DEEPEST_EARLIER_MERGE)
    }

    pub fn is_unsettled(&self, path: &RepoPath) -> bool {
        is_at_or_under(&self.unsettled, path)
    }

    pub fn disputes(
        &self,
        stager: &mut TreeStager<'_>,
        ours: Option<&ObjectId>,
        theirs: Option<&ObjectId>,
    ) -> Result<Vec<(PathConflict, ConflictedEntry)>, MergeError> {
        if self.unsettled.is_empty() {
            return Ok(Vec::new());
        }
        let mut disputes = Vec::new();
        for (path, change) in TreeManifestEngine::diff_staged(stager, ours, theirs)? {
            if !self.is_unsettled(&path) {
                continue;
            }
            let (ours, theirs) = match change {
                TreeDiffChange::Added(new) => (None, Some(new)),
                TreeDiffChange::Modified { old, new } => (Some(old), Some(new)),
                TreeDiffChange::Deleted(old) => (Some(old), None),
            };
            let merged = merge_entry(stager, &path, None, ours, theirs, MergeOptions::default())?;
            let conflict = match merged {
                EntryMerge::Conflict(conflict) => conflict,
                _ if ours.is_some() && theirs.is_some() => PathConflict::ContentConflict {
                    path: path.clone(),
                    hunks: Vec::new(),
                },
                _ => PathConflict::ModifyDelete {
                    path: path.clone(),
                    modified_in_ours: ours.is_some(),
                },
            };
            let entry = ConflictedEntry {
                path,
                base: None,
                ours,
                theirs,
            };
            disputes.push((conflict, entry));
        }
        Ok(disputes)
    }
}

struct Search<'s, 'c> {
    engine: &'s DerivationEngine,
    stager: &'s mut TreeStager<'c>,
    found: HashMap<Vec<ObjectId>, SharedBase>,
}

impl Search<'_, '_> {
    fn merge(&mut self, bases: &[ObjectId], left: usize) -> Result<SharedBase, MergeError> {
        if let Some(found) = self.found.get(bases) {
            return Ok(found.clone());
        }
        let Some((first, rest)) = bases.split_first() else {
            return Ok(SharedBase::default());
        };
        let mut tree = self.engine.derive_tree_manifest(first)?;
        let mut unsettled = BTreeSet::new();
        let mut merged = *first;
        for next in rest {
            let next_tree = self.engine.derive_tree_manifest(next)?;
            if left == 0 {
                let differing =
                    TreeManifestEngine::diff_staged(self.stager, Some(&tree), Some(&next_tree))?;
                unsettled.extend(differing.into_keys());
                continue;
            }
            let deeper = self.engine.merge_bases(&merged, next)?;
            let deeper = self.merge(&deeper, left - 1)?;
            let outcome =
                ThreeWayMerger::merge_onto(self.stager, &deeper, &tree, &next_tree, None)?;
            let mutations = match outcome {
                MergeOutcome::Clean {
                    mutations_from_ours,
                    ..
                } => mutations_from_ours,
                MergeOutcome::Conflicted {
                    conflicts,
                    clean_mutations_from_ours,
                    ..
                } => {
                    unsettled.extend(conflicts.iter().map(|conflict| conflict.path().clone()));
                    clean_mutations_from_ours
                }
            };
            tree = self.stager.apply(Some(tree), &mutations)?;
            merged = *next;
        }
        let found = SharedBase {
            tree: Some(tree),
            unsettled,
        };
        self.found.insert(bases.to_vec(), found.clone());
        Ok(found)
    }
}
