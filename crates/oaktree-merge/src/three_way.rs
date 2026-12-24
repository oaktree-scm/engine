use crate::MergeError;
use crate::text_merge::{
    ConflictHunk, TextMergeOptions, TextMergeResult, merge_text_three_way_opts,
};
use oaktree_core::{Changeset, FileMode, FileMutation, RepoPath};
use oaktree_crypto::{HybridKeypair, ObjectId};
use oaktree_derive::{
    DerivationEngine, DeriveError, FileEntry, TreeDiffChange, TreeManifestEngine, TreeStager,
};
use serde::{Deserialize, Serialize};
use smallvec::smallvec;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathConflict {
    ModifyDelete {
        path: RepoPath,
        modified_in_ours: bool,
    },
    ModeConflict {
        path: RepoPath,
        ours_mode: FileMode,
        theirs_mode: FileMode,
    },
    BinaryOrSymlinkConflict {
        path: RepoPath,
    },
    ContentConflict {
        path: RepoPath,
        hunks: Vec<ConflictHunk>,
    },
    FileDirectoryCollision {
        path: RepoPath,
    },
}

impl PathConflict {
    pub fn from_the_other_side(self) -> Self {
        match self {
            Self::ModifyDelete {
                path,
                modified_in_ours,
            } => Self::ModifyDelete {
                path,
                modified_in_ours: !modified_in_ours,
            },
            Self::ModeConflict {
                path,
                ours_mode,
                theirs_mode,
            } => Self::ModeConflict {
                path,
                ours_mode: theirs_mode,
                theirs_mode: ours_mode,
            },
            Self::ContentConflict { path, hunks } => Self::ContentConflict {
                path,
                hunks: hunks
                    .into_iter()
                    .map(|hunk| ConflictHunk {
                        ours_lines: hunk.theirs_lines,
                        theirs_lines: hunk.ours_lines,
                        ..hunk
                    })
                    .collect(),
            },
            same => same,
        }
    }

    pub fn path(&self) -> &RepoPath {
        match self {
            Self::ModifyDelete { path, .. }
            | Self::ModeConflict { path, .. }
            | Self::BinaryOrSymlinkConflict { path }
            | Self::ContentConflict { path, .. }
            | Self::FileDirectoryCollision { path } => path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictedEntry {
    pub path: RepoPath,
    pub base: Option<FileEntry>,
    pub ours: Option<FileEntry>,
    pub theirs: Option<FileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MergeOutcome {
    Clean {
        lca: Option<ObjectId>,
        mutations_from_ours: BTreeMap<RepoPath, FileMutation>,
    },
    Conflicted {
        lca: Option<ObjectId>,
        conflicts: Vec<PathConflict>,
        entries: Vec<ConflictedEntry>,
        clean_mutations_from_ours: BTreeMap<RepoPath, FileMutation>,
    },
}

pub const ORIGINAL_AUTHOR_META_KEY: &str = "oak.original-author";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RebaseStackOutcome {
    Rebased {
        mapping: Vec<(ObjectId, ObjectId)>,
        new_tip: ObjectId,
    },
    HaltedOnConflict {
        failed_changeset: ObjectId,
        completed_mapping: Vec<(ObjectId, ObjectId)>,
        conflicts: Vec<PathConflict>,
        entries: Vec<ConflictedEntry>,
        clean_mutations: BTreeMap<RepoPath, FileMutation>,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MergeOptions {
    pub refuse_content_merge: bool,
    pub combine_rust_additions: bool,
}

pub enum EntryMerge {
    KeepOurs,
    Take(FileMutation),
    Conflict(PathConflict),
}

fn upsert(file: FileEntry) -> FileMutation {
    FileMutation::Upsert {
        blob_id: file.blob_id,
        mode: file.mode,
        size: file.size,
    }
}

fn merge_modes(base: Option<FileMode>, ours: FileMode, theirs: FileMode) -> Option<FileMode> {
    if ours == theirs || base == Some(theirs) {
        Some(ours)
    } else if base == Some(ours) {
        Some(theirs)
    } else {
        None
    }
}

pub fn merge_entry(
    stager: &mut TreeStager<'_>,
    path: &RepoPath,
    base: Option<FileEntry>,
    ours: Option<FileEntry>,
    theirs: Option<FileEntry>,
    options: MergeOptions,
) -> Result<EntryMerge, MergeError> {
    if ours == theirs || base == theirs {
        return Ok(EntryMerge::KeepOurs);
    }
    if base == ours {
        return Ok(EntryMerge::Take(match theirs {
            Some(file) => upsert(file),
            None => FileMutation::Delete,
        }));
    }
    let (Some(o), Some(t)) = (ours, theirs) else {
        return Ok(EntryMerge::Conflict(PathConflict::ModifyDelete {
            path: path.clone(),
            modified_in_ours: ours.is_some(),
        }));
    };
    let Some(mode) = merge_modes(base.map(|b| b.mode), o.mode, t.mode) else {
        return Ok(EntryMerge::Conflict(PathConflict::ModeConflict {
            path: path.clone(),
            ours_mode: o.mode,
            theirs_mode: t.mode,
        }));
    };
    let base_blob = base.map(|b| b.blob_id);
    if o.blob_id == t.blob_id || base_blob == Some(t.blob_id) {
        return Ok(EntryMerge::Take(upsert(FileEntry { mode, ..o })));
    }
    if base_blob == Some(o.blob_id) {
        return Ok(EntryMerge::Take(upsert(FileEntry { mode, ..t })));
    }
    let unmergeable =
        EntryMerge::Conflict(PathConflict::BinaryOrSymlinkConflict { path: path.clone() });
    let any_symlink =
        [Some(o.mode), Some(t.mode), base.map(|b| b.mode)].contains(&Some(FileMode::Symlink));
    if any_symlink || options.refuse_content_merge {
        return Ok(unmergeable);
    }
    let base_bytes = match base_blob {
        Some(id) => stager.blob_bytes(&id)?,
        None => Vec::new(),
    };
    let ours_bytes = stager.blob_bytes(&o.blob_id)?;
    let theirs_bytes = stager.blob_bytes(&t.blob_id)?;
    if [&base_bytes, &ours_bytes, &theirs_bytes]
        .iter()
        .any(|b| b.contains(&0))
    {
        return Ok(unmergeable);
    }
    let how = TextMergeOptions {
        combine_rust_additions: options.combine_rust_additions
            && path.file_name().ends_with(".rs"),
        ..TextMergeOptions::default()
    };
    Ok(
        match merge_text_three_way_opts(&base_bytes, &ours_bytes, &theirs_bytes, how) {
            TextMergeResult::Clean(merged) => {
                let size = merged.len() as u64;
                EntryMerge::Take(FileMutation::Upsert {
                    blob_id: stager.stage_blob(merged),
                    mode,
                    size,
                })
            }
            TextMergeResult::Conflicted { hunks, .. } => {
                EntryMerge::Conflict(PathConflict::ContentConflict {
                    path: path.clone(),
                    hunks,
                })
            }
        },
    )
}

pub struct ThreeWayMerger;

impl ThreeWayMerger {
    pub fn merge_trees(
        stager: &mut TreeStager<'_>,
        base_tree: Option<&ObjectId>,
        ours_tree: &ObjectId,
        theirs_tree: &ObjectId,
        lca: Option<ObjectId>,
    ) -> Result<MergeOutcome, MergeError> {
        let changes = TreeManifestEngine::diff_staged(stager, base_tree, Some(theirs_tree))?;
        let mut mutations = BTreeMap::new();
        let mut conflicts = Vec::new();
        let mut entries = Vec::new();
        for (path, change) in changes {
            let (base, theirs) = match change {
                TreeDiffChange::Added(new) => (None, Some(new)),
                TreeDiffChange::Modified { old, new } => (Some(old), Some(new)),
                TreeDiffChange::Deleted(old) => (Some(old), None),
            };
            let ours = stager.file_at(Some(ours_tree), &path)?;
            match merge_entry(stager, &path, base, ours, theirs, MergeOptions::default())? {
                EntryMerge::KeepOurs => {}
                EntryMerge::Take(mutation) => {
                    mutations.insert(path, mutation);
                }
                EntryMerge::Conflict(conflict) => {
                    conflicts.push(conflict);
                    entries.push(ConflictedEntry {
                        path,
                        base,
                        ours,
                        theirs,
                    });
                }
            }
        }

        match stager.apply(Some(*ours_tree), &mutations) {
            Ok(_) => {}
            Err(DeriveError::PathCollision(paths)) => {
                for path in paths {
                    let ours = stager.file_at(Some(ours_tree), &path)?;
                    let theirs = stager.file_at(Some(theirs_tree), &path)?;
                    mutations.retain(|p, _| !p.matches_prefix(&path));
                    conflicts.push(PathConflict::FileDirectoryCollision { path: path.clone() });
                    entries.push(ConflictedEntry {
                        path,
                        base: None,
                        ours,
                        theirs,
                    });
                }
            }
            Err(other) => return Err(other.into()),
        }

        Ok(if conflicts.is_empty() {
            MergeOutcome::Clean {
                lca,
                mutations_from_ours: mutations,
            }
        } else {
            MergeOutcome::Conflicted {
                lca,
                conflicts,
                entries,
                clean_mutations_from_ours: mutations,
            }
        })
    }

    pub fn revert_changeset(
        engine: &DerivationEngine,
        ours: &ObjectId,
        target: &ObjectId,
    ) -> Result<MergeOutcome, MergeError> {
        let parent = engine.cas().get_changeset(target)?.parents.first().copied();
        Self::revert_back_to(engine, ours, target, parent.as_ref())
    }

    pub fn revert_back_to(
        engine: &DerivationEngine,
        ours: &ObjectId,
        target: &ObjectId,
        before: Option<&ObjectId>,
    ) -> Result<MergeOutcome, MergeError> {
        let mut stager = TreeStager::new(engine.cas());
        let before = match before {
            Some(id) => engine.derive_tree_manifest(id)?,
            None => stager.apply(None, &BTreeMap::new())?,
        };
        let outcome = Self::merge_trees(
            &mut stager,
            Some(&engine.derive_tree_manifest(target)?),
            &engine.derive_tree_manifest(ours)?,
            &before,
            Some(*target),
        )?;
        engine.cas().put_batch(&stager.take_pending())?;
        Ok(outcome)
    }

    pub fn merge_changesets(
        engine: &DerivationEngine,
        ours: &ObjectId,
        theirs: &ObjectId,
    ) -> Result<MergeOutcome, MergeError> {
        let mut stager = TreeStager::new(engine.cas());
        let bases = engine.merge_bases(ours, theirs)?;
        let base_tree = virtual_base_tree(engine, &mut stager, &bases)?;
        let ours_tree = engine.derive_tree_manifest(ours)?;
        let theirs_tree = engine.derive_tree_manifest(theirs)?;
        let outcome = Self::merge_trees(
            &mut stager,
            base_tree.as_ref(),
            &ours_tree,
            &theirs_tree,
            bases.first().copied(),
        )?;
        engine.cas().put_batch(&stager.take_pending())?;
        Ok(outcome)
    }
}

fn virtual_base_tree(
    engine: &DerivationEngine,
    stager: &mut TreeStager<'_>,
    bases: &[ObjectId],
) -> Result<Option<ObjectId>, MergeError> {
    let Some((first, rest)) = bases.split_first() else {
        return Ok(None);
    };
    let mut tree = engine.derive_tree_manifest(first)?;
    let mut merged = *first;
    for next in rest {
        let deeper = engine.merge_bases(&merged, next)?;
        let deeper_tree = virtual_base_tree(engine, stager, &deeper)?;
        let next_tree = engine.derive_tree_manifest(next)?;
        let mutations = match ThreeWayMerger::merge_trees(
            stager,
            deeper_tree.as_ref(),
            &tree,
            &next_tree,
            None,
        )? {
            MergeOutcome::Clean {
                mutations_from_ours,
                ..
            } => mutations_from_ours,
            MergeOutcome::Conflicted {
                clean_mutations_from_ours: mut mutations,
                entries,
                ..
            } => {
                for entry in entries {
                    if entry.ours.is_some() {
                        mutations.insert(entry.path, FileMutation::Delete);
                    }
                }
                mutations
            }
        };
        tree = stager.apply(Some(tree), &mutations)?;
        merged = *next;
    }
    Ok(Some(tree))
}

#[derive(Clone, Copy)]
pub struct Signer<'a> {
    pub key: &'a HybridKeypair,
    pub author: Option<&'a str>,
}

impl Signer<'_> {
    pub fn sign_again(&self, changeset: &mut Changeset, original: &Changeset) {
        if let Some(name) = self.author.filter(|name| **name != changeset.author) {
            let first = std::mem::replace(&mut changeset.author, name.to_string());
            changeset
                .metadata
                .entry(ORIGINAL_AUTHOR_META_KEY.to_string())
                .or_insert(first);
        }
        changeset.drop_cosignatures_unless_same_work(original);
        changeset.sign(self.key);
    }
}

pub fn rebase_changeset_stack(
    engine: &DerivationEngine,
    stack: &[ObjectId],
    onto_changeset: &ObjectId,
    signer: Option<Signer<'_>>,
    timestamp_ns: i64,
) -> Result<RebaseStackOutcome, MergeError> {
    let mut tip = *onto_changeset;
    let mut mapping = Vec::with_capacity(stack.len());
    for (step, original_id) in stack.iter().enumerate() {
        let original = engine.cas().get_changeset(original_id)?;
        let base_tree = match original.parents.first() {
            Some(p) => Some(engine.derive_tree_manifest(p)?),
            None => None,
        };
        let onto_tree = engine.derive_tree_manifest(&tip)?;
        let own_tree = engine.derive_tree_manifest(original_id)?;
        let mut stager = TreeStager::new(engine.cas());
        let outcome = ThreeWayMerger::merge_trees(
            &mut stager,
            base_tree.as_ref(),
            &onto_tree,
            &own_tree,
            original.parents.first().copied(),
        )?;
        engine.cas().put_batch(&stager.take_pending())?;
        match outcome {
            MergeOutcome::Clean {
                mutations_from_ours,
                ..
            } => {
                if mutations_from_ours.is_empty() && !original.mutations.is_empty() {
                    mapping.push((*original_id, tip));
                    continue;
                }
                let mut rebased = Changeset {
                    parents: smallvec![tip],
                    depth: engine.depth_above(&[tip])?,
                    timestamp_ns: timestamp_ns.saturating_add(step as i64),
                    mutations: mutations_from_ours,
                    signature: None,
                    ..original.clone()
                };
                match signer {
                    Some(signer) => signer.sign_again(&mut rebased, &original),
                    None => rebased.drop_cosignatures_unless_same_work(&original),
                }
                let new_id = engine.cas().put_changeset(&rebased)?;
                engine.derive_tree_manifest(&new_id)?;
                mapping.push((*original_id, new_id));
                tip = new_id;
            }
            MergeOutcome::Conflicted {
                conflicts,
                entries,
                clean_mutations_from_ours,
                ..
            } => {
                return Ok(RebaseStackOutcome::HaltedOnConflict {
                    failed_changeset: *original_id,
                    completed_mapping: mapping,
                    conflicts,
                    entries,
                    clean_mutations: clean_mutations_from_ours,
                });
            }
        }
    }
    Ok(RebaseStackOutcome::Rebased {
        mapping,
        new_tip: tip,
    })
}

pub fn touched_paths(stack: &[Changeset]) -> BTreeSet<RepoPath> {
    stack
        .iter()
        .flat_map(|cs| cs.mutations.keys().cloned())
        .collect()
}
