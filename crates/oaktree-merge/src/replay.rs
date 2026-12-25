use crate::MergeError;
use crate::landing::LandingPolicy;
use crate::stack::{StackShape, StackTrees, as_mutations, newest_of};
use crate::three_way::{EntryMerge, MergeOptions, PathConflict, merge_entry};
use crate::shared_base::SharedBase;
use oaktree_core::{Changeset, FileMode, FileMutation, RepoPath, validate_safe_symlink_target};
use oaktree_crypto::{HybridPublicKey, KeyRing, ObjectId};
use oaktree_derive::{
    DerivationEngine, DeriveError, DerivedRecord, FileEntry, TreeManifestEngine, TreeStager,
};
use oaktree_storage::{DerivedSlot, ObjectKind, Position, SegmentCas};
use std::collections::BTreeMap;

pub const REPLAYED_FROM_META_KEY: &str = "oak.replayed-from";
pub const MAX_STACK_CHANGESETS: usize = 4096;
const LONGEST_SUBJECT: usize = 200;

#[derive(Debug, Clone)]
pub struct LandCandidate {
    pub changeset: Changeset,
    pub author_public_key: Option<HybridPublicKey>,
    pub is_vouched: bool,
}

#[derive(Debug, Clone)]
pub struct StagedChangeset {
    pub original_id: ObjectId,
    pub changeset: Changeset,
    pub changeset_id: ObjectId,
    pub tree_id: ObjectId,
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
    originals: Vec<(ObjectKind, Vec<u8>)>,
}

#[derive(Debug, Clone)]
pub struct Replayed {
    pub changes: Vec<StagedChangeset>,
    pub line: Vec<ObjectId>,
    pub moved: bool,
}

type ReplayResult = Result<Result<Replayed, StackRejection>, MergeError>;

fn collided(paths: Vec<RepoPath>) -> StackRejection {
    StackRejection {
        conflicts: paths
            .into_iter()
            .map(|path| PathConflict::FileDirectoryCollision { path })
            .collect(),
        reason: None,
    }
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
            originals: Vec::new(),
        })
    }

    pub fn replay(
        &mut self,
        stack: &[LandCandidate],
        policy: &LandingPolicy,
        keys: &KeyRing,
    ) -> ReplayResult {
        let shape = StackShape::of(stack.iter().map(|candidate| &candidate.changeset))?;
        if let Some(rejection) = self.check_ancestry(&shape)? {
            return Ok(Err(rejection));
        }
        if shape.is_straight {
            self.replay_line(stack, policy, keys)
        } else {
            self.join(stack, &shape, policy, keys)
        }
    }

    fn join(
        &mut self,
        stack: &[LandCandidate],
        shape: &StackShape,
        policy: &LandingPolicy,
        keys: &KeyRing,
    ) -> ReplayResult {
        let engine = self.engine;
        let changes = || stack.iter().map(|candidate| &candidate.changeset);
        let trees = match StackTrees::build(engine, &mut self.stager, shape, changes()) {
            Ok(trees) => trees,
            Err(MergeError::Derive(DeriveError::PathCollision(paths))) => {
                return Ok(Err(collided(paths)));
            }
            Err(other) => return Err(other),
        };
        let bases = newest_of(engine, &shape.outside)?;
        let base = SharedBase::of(engine, &mut self.stager, &bases)?;
        let base_tree = base.tree;
        let (Some(head), Some(last)) = (shape.ids.last().copied(), stack.last()) else {
            return Err(MergeError::InvalidStack("the stack is empty".to_string()));
        };
        let head_tree = trees.of(&head);
        let mut brought = as_mutations(TreeManifestEngine::diff_staged(
            &self.stager,
            base_tree.as_ref(),
            head_tree.as_ref(),
        )?);
        brought.retain(|path, _| !base.is_unsettled(path));
        let disputes = base.disputes(&mut self.stager, self.tree.as_ref(), head_tree.as_ref())?;
        if !disputes.is_empty() {
            return Ok(Err(StackRejection {
                conflicts: disputes.into_iter().map(|(conflict, _)| conflict).collect(),
                reason: None,
            }));
        }
        let own = trees.own_paths(&self.stager, changes())?;
        if let Some(path) = brought.keys().find(|path| !own.contains(*path)) {
            return Ok(Err(StackRejection::because(&format!(
                "a merge in these changes undoes what the branch has in '{path}', and no change \
                 says so; undo it in a change of its own"
            ))));
        }

        let mut staged = Vec::with_capacity(stack.len() + 1);
        for (id, candidate) in shape.ids.iter().zip(stack) {
            let Some(tree_id) = trees.of(id) else {
                return Err(MergeError::InvalidStack(format!("change {id} has no files")));
            };
            staged.push(StagedChangeset {
                original_id: *id,
                changeset: candidate.changeset.clone(),
                changeset_id: *id,
                tree_id,
            });
        }
        let (line, below) = shape.line_to(changes());
        if below == self.tip && bases.as_slice() == self.tip.as_slice() {
            self.tip = Some(head);
            self.next_depth = last.changeset.depth.saturating_add(1);
            self.tree = head_tree;
            return Ok(Ok(Replayed {
                changes: staged,
                line,
                moved: false,
            }));
        }

        if !policy.allow_path_automerge {
            return Ok(Err(StackRejection::because(
                "the branch moved and its policy forbids automatic merging",
            )));
        }
        if let Some(rejection) = self.check_fences(brought.keys(), base_tree, policy)? {
            return Ok(Err(rejection));
        }
        let mutations = match self.rebase_mutations(base_tree, self.tree, &brought, policy)? {
            Ok(mutations) => mutations,
            Err(conflicts) => {
                return Ok(Err(StackRejection {
                    conflicts,
                    reason: None,
                }));
            }
        };
        let tree_id = match self.stager.apply(self.tree, &mutations) {
            Ok(tree) => tree,
            Err(DeriveError::PathCollision(paths)) => return Ok(Err(collided(paths))),
            Err(other) => return Err(other.into()),
        };
        let title = last.changeset.message.lines().next().unwrap_or_default();
        let subject: String = title.chars().take(LONGEST_SUBJECT).collect();
        let mut merge = Changeset {
            parents: self.tip.into_iter().chain([head]).collect(),
            depth: self.next_depth.max(last.changeset.depth.saturating_add(1)),
            author: last.changeset.author.clone(),
            message: format!("merge \"{subject}\""),
            metadata: BTreeMap::new(),
            mutations,
            signature: None,
            ..last.changeset
        };
        merge.sign(&keys.current().signer);
        merge.validate_hygiene()?;
        let changeset_id = merge.changeset_id();
        self.tip = Some(changeset_id);
        self.next_depth = merge.depth.saturating_add(1);
        self.tree = Some(tree_id);
        staged.push(StagedChangeset {
            original_id: changeset_id,
            changeset: merge,
            changeset_id,
            tree_id,
        });
        Ok(Ok(Replayed {
            changes: staged,
            line: vec![changeset_id],
            moved: true,
        }))
    }

    fn replay_line(
        &mut self,
        stack: &[LandCandidate],
        policy: &LandingPolicy,
        keys: &KeyRing,
    ) -> ReplayResult {
        let base = stack[0].changeset.parents.first().copied();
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
        let touched = stack.iter().flat_map(|candidate| candidate.changeset.mutations.keys());
        if !fast_forward && let Some(rejection) = self.check_fences(touched, base_tree, policy)? {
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
                Err(DeriveError::PathCollision(paths)) => return Ok(Err(collided(paths))),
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
                changeset.validate_hygiene()?;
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
            });
        }
        if !fast_forward {
            self.originals.extend(
                stack.iter().map(|c| (ObjectKind::Changeset, c.changeset.encode_canonical())),
            );
        }
        self.tip = tip;
        self.next_depth = next_depth;
        self.tree = tree;
        Ok(Ok(Replayed {
            line: staged.iter().map(|item| item.changeset_id).collect(),
            changes: staged,
            moved: !fast_forward,
        }))
    }

    pub fn finish(
        mut self,
        stack: &[StagedChangeset],
    ) -> (Vec<(ObjectKind, Vec<u8>)>, Vec<DerivedRecord>) {
        let mut objects = self.stager.take_pending();
        objects.append(&mut self.originals);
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
        shape: &StackShape,
    ) -> Result<Option<StackRejection>, MergeError> {
        for id in &shape.outside {
            let on_branch = match self.branch_tip {
                Some(tip) if self.engine.cas().holds(id)? => self.engine.is_ancestor(id, &tip)?,
                _ => false,
            };
            if !on_branch {
                return Ok(Some(StackRejection::because(if shape.is_straight {
                    "the base changeset is not on the target branch; land the whole stack or sync \
                     first"
                } else {
                    "a merge brings in history that is not on the target branch; land that \
                     history with it or first"
                })));
            }
        }
        Ok(None)
    }

    fn check_fences<'p>(
        &self,
        touched: impl Iterator<Item = &'p RepoPath> + Clone,
        base_tree: Option<ObjectId>,
        policy: &LandingPolicy,
    ) -> Result<Option<StackRejection>, MergeError> {
        for fence in &policy.fenced_prefixes {
            if touched.clone().any(|path| path.matches_prefix(fence))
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

pub fn validate_candidate(
    cas: &SegmentCas,
    candidate: &LandCandidate,
    policy: &LandingPolicy,
) -> Result<(), MergeError> {
    if candidate.is_vouched {
        return validate_candidate_files(cas, &candidate.changeset);
    }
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
