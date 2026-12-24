use std::collections::{BTreeSet, HashMap, HashSet};
use oaktree_crypto::ObjectId;
use oaktree_derive::DerivationEngine;
use serde::{Deserialize, Serialize};
use crate::MergeError;

const EXACT_SEARCH_LIMIT: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BisectStep {
    Found(ObjectId),
    Test {
        changeset: ObjectId,
        suspects: usize,
    },
    OnlySkippedLeft(Vec<ObjectId>),
}

fn suspects(
    engine: &DerivationEngine,
    newest: &ObjectId,
    good: &[ObjectId],
) -> Result<Vec<(ObjectId, Vec<ObjectId>)>, MergeError> {
    let is_cleared = |id: &ObjectId| -> Result<bool, MergeError> {
        for known_good in good {
            if engine.is_ancestor(id, known_good)? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let mut opened = HashSet::new();
    let mut parents_first = Vec::new();
    let mut stack: Vec<(ObjectId, Option<Vec<ObjectId>>)> = vec![(*newest, None)];
    while let Some((id, visited)) = stack.pop() {
        if let Some(parents) = visited {
            parents_first.push((id, parents));
        } else if opened.insert(id) && !is_cleared(&id)? {
            let parents = engine.position(&id)?.parents;
            stack.push((id, Some(parents.clone())));
            stack.extend(parents.into_iter().map(|p| (p, None)));
        }
    }
    Ok(parents_first)
}

pub fn bisect_step(
    engine: &DerivationEngine,
    good: &[ObjectId],
    bad: &ObjectId,
    skipped: &[ObjectId],
) -> Result<BisectStep, MergeError> {
    let suspects = suspects(engine, bad, good)?;
    if suspects.is_empty() {
        return Err(MergeError::InvalidStack(format!(
            "the bad changeset {bad} is part of the history of a good one"
        )));
    }
    if suspects.len() == 1 {
        return Ok(BisectStep::Found(*bad));
    }
    let skipped: HashSet<&ObjectId> = skipped.iter().collect();
    let eligible = |id: &ObjectId| id != bad && !skipped.contains(id);
    let half = suspects.len() / 2;
    let chosen = if suspects.len() <= EXACT_SEARCH_LIMIT {
        let position: HashMap<ObjectId, usize> = suspects
            .iter()
            .enumerate()
            .map(|(index, (id, _))| (*id, index))
            .collect();
        let words = suspects.len().div_ceil(64);
        let mut reach: Vec<Vec<u64>> = Vec::with_capacity(suspects.len());
        for (index, (_, parents)) in suspects.iter().enumerate() {
            let mut bits = vec![0u64; words];
            bits[index / 64] |= 1 << (index % 64);
            for parent in parents.iter().filter_map(|p| position.get(p)) {
                for (word, other) in bits.iter_mut().zip(&reach[*parent]) {
                    *word |= other;
                }
            }
            reach.push(bits);
        }
        suspects
            .iter()
            .zip(&reach)
            .filter(|((id, _), _)| eligible(id))
            .max_by_key(|(_, bits)| {
                let count: usize = bits.iter().map(|w| w.count_ones() as usize).sum();
                count.min(suspects.len() - count)
            })
            .map(|((id, _), _)| *id)
    } else {
        let (older, newer) = suspects.split_at(half);
        newer
            .iter()
            .map(|(id, _)| id)
            .find(|id| eligible(id))
            .or_else(|| older.iter().rev().map(|(id, _)| id).find(|id| eligible(id)))
            .copied()
    };
    Ok(match chosen {
        Some(changeset) => BisectStep::Test {
            changeset,
            suspects: suspects.len(),
        },
        None => {
            let left: BTreeSet<ObjectId> = suspects.into_iter().map(|(id, _)| id).collect();
            BisectStep::OnlySkippedLeft(left.into_iter().collect())
        }
    })
}
