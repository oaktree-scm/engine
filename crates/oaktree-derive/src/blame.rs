use crate::derived::{Derived, Made, Plan, Stage, Wanted, When};
use crate::tree::{FileEntry, TreeManifestEngine};
use crate::{DerivationEngine, DeriveError};
use oaktree_core::diff::split_lines_bytes;
use oaktree_core::{Changeset, DiffOp, RepoPath, histogram_diff_lines};
use oaktree_crypto::{HashDomain, ObjectId, hash_domain};
use oaktree_storage::{DerivedSlot, ObjectKind};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameSpan {
    pub start_line: usize,
    pub line_count: usize,
    pub origin_changeset: ObjectId,
    pub author: String,
    pub timestamp_ns: i64,
    pub origin_start_line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameArtifact {
    pub path: RepoPath,
    pub revision: ObjectId,
    pub total_lines: usize,
    pub spans: Vec<BlameSpan>,
}

pub enum BlameBasis {
    Unchanged,
    Changed {
        change: Box<Changeset>,
        file: FileEntry,
        earlier: Vec<FileEntry>,
    },
}

#[derive(Default)]
pub struct BlameStage {
    made: HashMap<ObjectId, BlameArtifact>,
    pending: Vec<(ObjectKind, Vec<u8>)>,
}

impl Stage for BlameStage {
    fn take_pending(&mut self) -> Vec<(ObjectKind, Vec<u8>)> {
        self.made.clear();
        std::mem::take(&mut self.pending)
    }
}

pub struct BlameOf;

fn file_at(
    engine: &DerivationEngine,
    change: &ObjectId,
    path: &RepoPath,
) -> Result<Option<FileEntry>, DeriveError> {
    let tree = engine.derive_tree_manifest(change)?;
    TreeManifestEngine::lookup_path(engine.cas(), &tree, path)
}

fn missing(path: &RepoPath) -> DeriveError {
    DeriveError::PathNotFound(path.to_string())
}

impl Derived for BlameOf {
    const SLOT: DerivedSlot = DerivedSlot::Blame;
    const WHEN: When = When::OnDemand;
    type Known = BlameBasis;
    type Stage<'a> = BlameStage;

    fn stage(_: &DerivationEngine) -> Self::Stage<'_> {
        BlameStage::default()
    }

    fn plan(
        engine: &DerivationEngine,
        wanted: &Wanted,
    ) -> Result<Plan<Self::Known>, DeriveError> {
        let path = RepoPath::new(&wanted.key)?;
        let file = file_at(engine, &wanted.of, &path)?.ok_or_else(|| missing(&path))?;
        let touched = engine.last_touched(&wanted.of, &path)?.ok_or_else(|| missing(&path))?;
        if touched != wanted.of {
            return Ok(Plan {
                known: BlameBasis::Unchanged,
                needs: vec![Wanted {
                    of: touched,
                    key: wanted.key.clone(),
                }],
            });
        }
        let change = engine.cas().get_changeset(&wanted.of)?;
        let mut needs = Vec::new();
        let mut earlier = Vec::new();
        for parent in &change.parents {
            if let Some(held) = file_at(engine, parent, &path)? {
                earlier.push(held);
                needs.push(Wanted {
                    of: *parent,
                    key: wanted.key.clone(),
                });
            }
        }
        if earlier.is_empty()
            && let Some(parent) = change.parents.first()
            && let Some(copied) = engine.copies_of(&wanted.of)?.remove(&path)
            && let Some(held) = file_at(engine, parent, &copied.source)?
        {
            earlier.push(held);
            needs.push(Wanted {
                of: *parent,
                key: copied.source.to_string(),
            });
        }
        Ok(Plan {
            known: BlameBasis::Changed {
                change: Box::new(change),
                file,
                earlier,
            },
            needs,
        })
    }

    fn make(
        engine: &DerivationEngine,
        stage: &mut Self::Stage<'_>,
        wanted: &Wanted,
        known: Self::Known,
        from: &[ObjectId],
    ) -> Result<Made, DeriveError> {
        let (change, file, earlier) = match known {
            BlameBasis::Unchanged => {
                let held = from.first().ok_or(DeriveError::PathNotFound(wanted.key.clone()))?;
                return Ok(Made::whole(*held));
            }
            BlameBasis::Changed {
                change,
                file,
                earlier,
            } => (change, file, earlier),
        };
        let text = engine.cas().get_blob_bytes(&file.blob_id)?;
        let total_lines = split_lines_bytes(&text).len();
        let mut origins: Vec<Option<BlameSpan>> = vec![None; total_lines];
        for (held, blame) in earlier.iter().zip(from) {
            let before = engine.cas().get_blob_bytes(&held.blob_id)?;
            let blame = match stage.made.get(blame) {
                Some(made) => made,
                None => &serde_json::from_slice(&engine.cas().get(blame)?.data)?,
            };
            inherit(&mut origins, blame, &before, &text);
        }
        let mut spans: Vec<BlameSpan> = Vec::new();
        for (index, origin) in origins.into_iter().enumerate() {
            let line = origin.unwrap_or_else(|| BlameSpan {
                start_line: 0,
                line_count: 1,
                origin_changeset: wanted.of,
                author: change.author.clone(),
                timestamp_ns: change.timestamp_ns,
                origin_start_line: index + 1,
            });
            match spans.last_mut() {
                Some(last)
                    if last.origin_changeset == line.origin_changeset
                        && last.origin_start_line + last.line_count == line.origin_start_line =>
                {
                    last.line_count += 1;
                }
                _ => spans.push(BlameSpan {
                    start_line: index + 1,
                    ..line
                }),
            }
        }
        let artifact = BlameArtifact {
            path: RepoPath::new(&wanted.key)?,
            revision: wanted.of,
            total_lines,
            spans,
        };
        let bytes = serde_json::to_vec(&artifact)?;
        let id = hash_domain(HashDomain::Derived, &bytes);
        stage.pending.push((ObjectKind::Derived, bytes));
        stage.made.insert(id, artifact);
        Ok(Made::whole(id))
    }
}

fn inherit(origins: &mut [Option<BlameSpan>], blame: &BlameArtifact, before: &[u8], after: &[u8]) {
    let mut lines: Vec<(usize, usize)> = Vec::with_capacity(blame.total_lines);
    for (span, held) in blame.spans.iter().enumerate() {
        lines.extend((0..held.line_count).map(|offset| (span, held.origin_start_line + offset)));
    }
    for op in histogram_diff_lines(before, after) {
        let DiffOp::Equal {
            old_start,
            new_start,
            len,
        } = op
        else {
            continue;
        };
        for offset in 0..len {
            if let (Some(slot @ None), Some((span, line))) =
                (origins.get_mut(new_start + offset), lines.get(old_start + offset))
            {
                *slot = Some(BlameSpan {
                    line_count: 1,
                    origin_start_line: *line,
                    ..blame.spans[*span].clone()
                });
            }
        }
    }
}

impl DerivationEngine {
    pub fn derive_blame(
        &self,
        changeset_id: &ObjectId,
        path: &RepoPath,
    ) -> Result<BlameArtifact, DeriveError> {
        let id = self.derive::<BlameOf>(Wanted {
            of: *changeset_id,
            key: path.to_string(),
        })?;
        Ok(serde_json::from_slice(&self.cas().get(&id)?.data)?)
    }
}
