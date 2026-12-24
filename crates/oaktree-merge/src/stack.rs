use crate::MergeError;
use crate::replay::MAX_STACK_CHANGESETS;
use oaktree_core::{Changeset, FileMutation, RepoPath};
use oaktree_crypto::ObjectId;
use crate::three_way::upsert;
use oaktree_derive::{DerivationEngine, DirEntry, TreeDiffChange, TreeStager};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub struct StackShape {
    pub ids: Vec<ObjectId>,
    pub outside: Vec<ObjectId>,
    pub is_straight: bool,
}

fn invalid(reason: impl Into<String>) -> MergeError {
    MergeError::InvalidStack(reason.into())
}

impl StackShape {
    pub fn of<'a>(
        stack: impl ExactSizeIterator<Item = &'a Changeset>,
    ) -> Result<Self, MergeError> {
        if stack.len() == 0 || stack.len() > MAX_STACK_CHANGESETS {
            return Err(invalid(format!(
                "a stack holds 1 to {MAX_STACK_CHANGESETS} changesets, got {}",
                stack.len()
            )));
        }
        let count = stack.len();
        let mut ids: Vec<ObjectId> = Vec::with_capacity(count);
        let mut places: HashMap<ObjectId, usize> = HashMap::with_capacity(count);
        let mut parents: Vec<&[ObjectId]> = Vec::with_capacity(count);
        let mut outside: Vec<ObjectId> = Vec::new();
        let mut built_on = vec![false; count];
        for (index, change) in stack.enumerate() {
            for parent in &change.parents {
                match places.get(parent) {
                    Some(place) => built_on[*place] = true,
                    None if !outside.contains(parent) => outside.push(*parent),
                    None => {}
                }
            }
            let id = change.changeset_id();
            if places.insert(id, index).is_some() {
                return Err(invalid(format!("change {id} is in the stack twice")));
            }
            ids.push(id);
            parents.push(&change.parents);
        }
        if outside.iter().any(|id| places.contains_key(id)) {
            return Err(invalid("each change must come after the ones it builds on"));
        }
        if let Some(loose) = built_on[..count - 1].iter().position(|used| !used) {
            return Err(invalid(format!(
                "nothing later in the stack builds on change {}",
                ids[loose]
            )));
        }
        let is_straight = parents.iter().all(|held| held.len() < 2)
            && (1..count).all(|index| parents[index].first() == Some(&ids[index - 1]));
        Ok(Self {
            is_straight,
            ids,
            outside,
        })
    }

    pub fn line_to<'a>(
        &self,
        stack: impl Iterator<Item = &'a Changeset>,
    ) -> (Vec<ObjectId>, Option<ObjectId>) {
        let first: HashMap<ObjectId, Option<ObjectId>> = self
            .ids
            .iter()
            .copied()
            .zip(stack.map(|change| change.parents.first().copied()))
            .collect();
        let mut line = Vec::new();
        let mut next = self.ids.last().copied();
        while let Some(id) = next
            && let Some(below) = first.get(&id)
        {
            line.push(id);
            next = *below;
        }
        line.reverse();
        (line, next)
    }
}

pub fn newest_of(
    engine: &DerivationEngine,
    ids: &[ObjectId],
) -> Result<Vec<ObjectId>, MergeError> {
    let mut newest = Vec::new();
    for id in ids {
        let mut covered = false;
        for other in ids.iter().filter(|other| *other != id) {
            covered = covered || engine.is_ancestor(id, other)?;
        }
        if !covered {
            newest.push(*id);
        }
    }
    Ok(newest)
}

pub fn base_of(
    engine: &DerivationEngine,
    stack: &[ObjectId],
) -> Result<Option<ObjectId>, MergeError> {
    let inside: HashSet<&ObjectId> = stack.iter().collect();
    let mut outside = Vec::new();
    for id in stack {
        for parent in engine.position(id)?.parents {
            if !inside.contains(&parent) && !outside.contains(&parent) {
                outside.push(parent);
            }
        }
    }
    let mut deepest = None;
    for id in newest_of(engine, &outside)? {
        deepest = deepest.max(Some((engine.position(&id)?.depth, id)));
    }
    Ok(deepest.map(|(_, id)| id))
}

pub struct StackTrees {
    trees: HashMap<ObjectId, ObjectId>,
}

impl StackTrees {
    pub fn build<'a>(
        engine: &DerivationEngine,
        stager: &mut TreeStager<'_>,
        shape: &StackShape,
        stack: impl Iterator<Item = &'a Changeset>,
    ) -> Result<Self, MergeError> {
        let mut trees = HashMap::new();
        for id in &shape.outside {
            trees.insert(*id, engine.derive_tree_manifest(id)?);
        }
        for (id, change) in shape.ids.iter().zip(stack) {
            let below = change.parents.first().and_then(|parent| trees.get(parent)).copied();
            trees.insert(*id, stager.apply(below, &change.mutations)?);
        }
        Ok(Self { trees })
    }

    pub fn of(&self, id: &ObjectId) -> Option<ObjectId> {
        self.trees.get(id).copied()
    }

    pub fn own_paths<'a>(
        &self,
        stager: &TreeStager<'_>,
        stack: impl Iterator<Item = &'a Changeset>,
    ) -> Result<BTreeSet<RepoPath>, MergeError> {
        let mut own = BTreeSet::new();
        for change in stack {
            for (path, mutation) in &change.mutations {
                if change.parents.len() < 2 || !self.comes_from_a_parent(stager, change, path, mutation)?
                {
                    own.insert(path.clone());
                }
            }
        }
        Ok(own)
    }

    fn comes_from_a_parent(
        &self,
        stager: &TreeStager<'_>,
        change: &Changeset,
        path: &RepoPath,
        mutation: &FileMutation,
    ) -> Result<bool, MergeError> {
        let made = mutation.file_entry();
        for parent in &change.parents {
            let held = match stager.entry_at(self.trees.get(parent), path.as_str())? {
                Some(DirEntry::File(file)) => Some((file.blob_id, file.mode, file.size)),
                Some(DirEntry::Subdir { .. }) => continue,
                None => None,
            };
            if held == made {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub fn touched_paths(
    engine: &DerivationEngine,
    stack: &[Changeset],
) -> Result<BTreeSet<RepoPath>, MergeError> {
    if stack.iter().all(|change| change.parents.len() < 2) {
        return Ok(stack.iter().flat_map(|change| change.mutations.keys().cloned()).collect());
    }
    let shape = StackShape::of(stack.iter())?;
    let mut stager = TreeStager::new(engine.cas());
    let trees = StackTrees::build(engine, &mut stager, &shape, stack.iter())?;
    trees.own_paths(&stager, stack.iter())
}

pub fn as_mutations(
    changes: BTreeMap<RepoPath, TreeDiffChange>,
) -> BTreeMap<RepoPath, FileMutation> {
    changes
        .into_iter()
        .map(|(path, change)| {
            let mutation = match change {
                TreeDiffChange::Added(new) | TreeDiffChange::Modified { new, .. } => upsert(new),
                TreeDiffChange::Deleted(_) => FileMutation::Delete,
            };
            (path, mutation)
        })
        .collect()
}
