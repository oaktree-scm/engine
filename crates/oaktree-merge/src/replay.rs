use crate::MergeError;
use crate::landing::LandingPolicy;
use crate::three_way::{EntryMerge, MergeOptions, PathConflict, merge_entry};
use oaktree_core::{Changeset, FileMode, FileMutation, RepoPath, validate_safe_symlink_target};
use oaktree_crypto::{HybridPublicKey, KeyRing, ObjectId};
use oaktree_derive::{DerivationEngine, DeriveError, DerivedRecord, FileEntry, TreeStager};
use oaktree_storage::{DerivedSlot, ObjectKind, Position, SegmentCas};
use std::collections::BTreeMap;

pub const REPLAYED_FROM_META_KEY: &str = "oak.replayed-from";
pub const MAX_STACK_CHANGESETS: usize = 4096;

#[derive(Debug, Clone)]
pub struct LandCandidate {
    pub changeset: Changeset,
    pub author_public_key: Option<HybridPublicKey>,
}

#[derive(Debug, Clone)]
pub struct StagedChangeset {
    pub original_id: ObjectId,
    pub changeset: Changeset,
    pub changeset_id: ObjectId,
    pub tree_id: ObjectId,
    pub replayed: bool,
}

impl StagedChangeset {
    pub fn position(&self) -> Position {
        Position {
            id: self.changeset_id,
            parents: self.changeset.parents.to_vec(),
            depth: self.changeset.depth,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StackRejection {
    pub conflicts: Vec<PathConflict>,
    pub reason: Option<String>,
}

impl StackRejection {
    pub fn because(reason: &str) -> Self {
        Self {
            conflicts: Vec::new(),
            reason: Some(reason.to_string()),
        }
    }
}

pub struct Replayer<'a> {
    engine: &'a DerivationEngine,
    stager: TreeStager<'a>,
    branch_tip: Option<ObjectId>,
    tip: Option<ObjectId>,
    next_depth: u64,
    tree: Option<ObjectId>,
}

impl<'a> Replayer<'a> {
    pub fn new(engine: &'a DerivationEngine, tip: Option<ObjectId>) -> Result<Self, MergeError> {
        let tree = match tip {
            Some(id) => Some(engine.derive_tree_manifest(&id)?),
            None => None,
        };
        Ok(Self {
            engine,
            stager: TreeStager::new(engine.cas()),
            branch_tip: tip,
            tip,
            next_depth: engine.depth_above(tip.as_slice())?,
            tree,
        })
    }

    pub fn replay(
        &mut self,
        stack: &[LandCandidate],
        policy: &LandingPolicy,
        keys: &KeyRing,
    ) -> Result<Result<Vec<StagedChangeset>, StackRejection>, MergeError> {
        validate_stack_shape(stack)?;
        let base = stack[0].changeset.parents.first().copied();
        if let Some(rejection) = self.check_ancestry(stack, base)? {
            return Ok(Err(rejection));
        }
        let fast_forward = base == self.tip;
        if !fast_forward && !policy.allow_path_automerge {
            return Ok(Err(StackRejection::because(
                "the branch moved and its policy forbids automatic rebase",
            )));
        }

        let base_tree = match base {
            Some(id) => Some(self.engine.derive_tree_manifest(&id)?),
            None => None,
        };
        if !fast_forward && let Some(rejection) = self.check_fences(stack, base_tree, policy)? {
            return Ok(Err(rejection));
        }

        let mut original_tree = base_tree;
        let mut tip = self.tip;
        let mut next_depth = self.next_depth;
        let mut tree = self.tree;
        let mut staged = Vec::with_capacity(stack.len());
        for candidate in stack {
            let original = &candidate.changeset;
            let original_id = original.changeset_id();
            let mutations = if fast_forward {
                original.mutations.clone()
            } else {
                match self.rebase_mutations(original_tree, tree, &original.mutations, policy)? {
                    Ok(mutations) => mutations,
                    Err(conflicts) => {
                        return Ok(Err(StackRejection {
                            conflicts,
                            reason: None,
                        }));
                    }
                }
            };
            let next_tree = match self.stager.apply(tree, &mutations) {
                Ok(id) => id,
                Err(DeriveError::PathCollision(paths)) => {
                    return Ok(Err(StackRejection {
                        conflicts: paths
                            .into_iter()
                            .map(|path| PathConflict::FileDirectoryCollision { path })
                            .collect(),
                        reason: None,
                    }));
                }
                Err(other) => return Err(other.into()),
            };
            if !fast_forward {
                original_tree = Some(self.stager.apply(original_tree, &original.mutations)?);
            }
            let changeset = if fast_forward {
                original.clone()
            } else {
                let mut changeset = Changeset {
                    parents: tip.into_iter().collect(),
                    depth: next_depth,
                    metadata: original.metadata.clone(),
                    mutations,
                    signature: None,
                    author: original.author.clone(),
                    message: original.message.clone(),
                    ..*original
                };
                changeset
                    .metadata
                    .entry(REPLAYED_FROM_META_KEY.to_string())
                    .or_insert_with(|| original_id.to_hex());
                if policy.require_pq_signature {
                    changeset.sign(&keys.current().signer);
                }
                changeset
            };
            next_depth = changeset.depth.saturating_add(1);
            let changeset_id = changeset.changeset_id();
            tip = Some(changeset_id);
            tree = Some(next_tree);
            staged.push(StagedChangeset {
                original_id,
                changeset,
                changeset_id,
                tree_id: next_tree,
                replayed: !fast_forward,
            });
        }
        self.tip = tip;
        self.next_depth = next_depth;
        self.tree = tree;
        Ok(Ok(staged))
    }

    pub fn finish(
        mut self,
        stack: &[StagedChangeset],
    ) -> (Vec<(ObjectKind, Vec<u8>)>, Vec<DerivedRecord>) {
        let mut objects = self.stager.take_pending();
        let mut records = Vec::with_capacity(stack.len());
        for item in stack {
            objects.push((ObjectKind::Changeset, item.changeset.encode_canonical()));
            records.push((
                DerivedSlot::TreeManifest,
                item.changeset_id,
                String::new(),
                item.tree_id,
            ));
        }
        (objects, records)
    }

    fn check_ancestry(
        &self,
        stack: &[LandCandidate],
        base: Option<ObjectId>,
    ) -> Result<Option<StackRejection>, MergeError> {
        let on_branch = |id: &ObjectId| -> Result<bool, MergeError> {
            match self.branch_tip {
                Some(tip) if self.engine.cas().holds(id)? => {
                    Ok(self.engine.is_ancestor(id, &tip)?)
                }
                _ => Ok(false),
            }
        };
        if let Some(id) = base
            && !on_branch(&id)?
        {
            return Ok(Some(StackRejection::because(
                "the base changeset is not on the target branch; land the whole stack or sync first",
            )));
        }
        for candidate in stack {
            for extra in candidate.changeset.parents.iter().skip(1) {
                if !on_branch(extra)? {
                    return Ok(Some(StackRejection::because(
                        "a merge brings in history that is not on the target branch; land that history first",
                    )));
                }
            }
        }
        Ok(None)
    }

    fn check_fences(
        &self,
        stack: &[LandCandidate],
        base_tree: Option<ObjectId>,
        policy: &LandingPolicy,
    ) -> Result<Option<StackRejection>, MergeError> {
        for fence in &policy.fenced_prefixes {
            let touched = stack.iter().any(|c| {
                c.changeset
                    .mutations
                    .keys()
                    .any(|p| p.matches_prefix(fence))
            });
            if touched
                && self.stager.entry_at(base_tree.as_ref(), fence.as_str())?
                    != self.stager.entry_at(self.tree.as_ref(), fence.as_str())?
            {
                return Ok(Some(StackRejection::because(&format!(
                    "{fence} is fenced and changed since this work began; sync and retry"
                ))));
            }
        }
        Ok(None)
    }

    fn rebase_mutations(
        &mut self,
        original_tree: Option<ObjectId>,
        onto_tree: Option<ObjectId>,
        mutations: &BTreeMap<RepoPath, FileMutation>,
        policy: &LandingPolicy,
    ) -> Result<Result<BTreeMap<RepoPath, FileMutation>, Vec<PathConflict>>, MergeError> {
        let options = MergeOptions {
            refuse_content_merge: !policy.allow_hunk_automerge,
            combine_rust_additions: policy.allow_additive_block_automerge,
        };
        let mut out = BTreeMap::new();
        let mut conflicts = Vec::new();
        for (path, mutation) in mutations {
            let base = self.stager.file_at(original_tree.as_ref(), path)?;
            let onto = self.stager.file_at(onto_tree.as_ref(), path)?;
            if base == onto {
                out.insert(path.clone(), mutation.clone());
                continue;
            }
            match merge_entry(
                &mut self.stager,
                path,
                base,
                onto,
                candidate_entry(mutation),
                options,
            )? {
                EntryMerge::KeepOurs => {}
                EntryMerge::Take(merged) => {
                    out.insert(path.clone(), merged);
                }
                EntryMerge::Conflict(conflict) => conflicts.push(conflict),
            }
        }
        Ok(if conflicts.is_empty() {
            Ok(out)
        } else {
            Err(conflicts)
        })
    }
}

fn candidate_entry(mutation: &FileMutation) -> Option<FileEntry> {
    mutation
        .file_entry()
        .map(|(blob_id, mode, size)| FileEntry {
            blob_id,
            mode,
            size,
        })
}

fn validate_stack_shape(stack: &[LandCandidate]) -> Result<(), MergeError> {
    if stack.is_empty() || stack.len() > MAX_STACK_CHANGESETS {
        return Err(MergeError::InvalidStack(format!(
            "a stack holds 1 to {MAX_STACK_CHANGESETS} changesets, got {}",
            stack.len()
        )));
    }
    for pair in stack.windows(2) {
        let expected = pair[0].changeset.changeset_id();
        if pair[1].changeset.parents.first() != Some(&expected) {
            return Err(MergeError::InvalidStack(
                "each changeset must be a child of the one before it".to_string(),
            ));
        }
    }
    Ok(())
}

pub fn validate_candidate(
    cas: &SegmentCas,
    candidate: &LandCandidate,
    policy: &LandingPolicy,
) -> Result<(), MergeError> {
    match &candidate.author_public_key {
        Some(key) if policy.require_pq_signature || candidate.changeset.signature.is_some() => {
            candidate.changeset.verify_signature(key)?;
        }
        None if policy.require_pq_signature => return Err(MergeError::SignatureRequired),
        _ => {}
    }
    validate_candidate_files(cas, &candidate.changeset)
}

pub fn validate_candidate_files(cas: &SegmentCas, changeset: &Changeset) -> Result<(), MergeError> {
    for (path, mutation) in &changeset.mutations {
        let Some((blob_id, mode, size)) = mutation.file_entry() else {
            continue;
        };
        if cas.blob_size(&blob_id)? != size {
            return Err(MergeError::InvalidStack(format!(
                "declared size of {path} does not match its content"
            )));
        }
        if mode == FileMode::Symlink {
            validate_safe_symlink_target(path, &cas.get_blob_bytes(&blob_id)?)?;
        }
    }
    Ok(())
}
