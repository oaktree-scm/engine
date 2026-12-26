use crate::DeriveError;
use oaktree_core::Position;
use oaktree_crypto::ObjectId;
use oaktree_storage::{MvccCatalog, SegmentCas, StorageError};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub const LINKS: &str = "derived.links";
const MOST_REMEMBERED: usize = 1 << 17;
const RECORDS_PER_COMMIT: usize = 10_000;
const WORTH_STORING: usize = 64;
const HISTORY_AT_ONCE: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Jump {
    to: ObjectId,
    depth: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Links {
    parents: SmallVec<[ObjectId; 2]>,
    depth: u64,
    straight_to: u64,
    jump: Option<Jump>,
}

#[derive(Default)]
struct Recent {
    young: HashMap<ObjectId, Arc<Links>>,
    old: HashMap<ObjectId, Arc<Links>>,
}

impl Recent {
    fn get(&mut self, id: &ObjectId) -> Option<Arc<Links>> {
        if let Some(found) = self.young.get(id) {
            return Some(Arc::clone(found));
        }
        let found = self.old.remove(id)?;
        self.insert(*id, Arc::clone(&found));
        Some(found)
    }

    fn insert(&mut self, id: ObjectId, links: Arc<Links>) {
        if self.young.len() >= MOST_REMEMBERED {
            self.old = std::mem::take(&mut self.young);
        }
        self.young.insert(id, links);
    }
}

#[derive(Default)]
pub struct AncestryCache {
    recent: Mutex<Recent>,
}

pub struct Ancestry<'a> {
    pub cas: &'a SegmentCas,
    pub catalog: &'a MvccCatalog,
    pub cache: &'a AncestryCache,
}

impl Ancestry<'_> {
    fn remember(&self, id: ObjectId, links: Links) -> Arc<Links> {
        let links = Arc::new(links);
        self.cache
            .recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, Arc::clone(&links));
        links
    }

    fn recall(&self, id: &ObjectId) -> Result<Option<Arc<Links>>, DeriveError> {
        let remembered = self
            .cache
            .recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id);
        if remembered.is_some() {
            return Ok(remembered);
        }
        let stored: Option<Links> = self.catalog.get_fact(LINKS, &id.to_hex())?;
        Ok(stored.map(|links| self.remember(*id, links)))
    }

    fn links(&self, id: &ObjectId) -> Result<Arc<Links>, DeriveError> {
        if let Some(known) = self.recall(id)? {
            return Ok(known);
        }
        let mut chain = Vec::new();
        if !self.cas.contains(id)
            && let Some(source) = self.cas.upstream().server()
            && let Some(mut past) = source.past(id, HISTORY_AT_ONCE)?
        {
            past.changes.sort_by_key(|change| std::cmp::Reverse(change.depth));
            chain = past.changes;
        } else {
            let mut next = Some(*id);
            while let Some(id) = next {
                let change = self.cas.get_changeset(&id)?;
                next = match change.parents.as_slice() {
                    [parent] if self.cas.can_reach(parent) && self.recall(parent)?.is_none() => {
                        Some(*parent)
                    }
                    _ => None,
                };
                chain.push(Position {
                    id,
                    parents: change.parents.to_vec(),
                    depth: change.depth,
                });
            }
        }
        self.learn(chain)?;
        self.recall(id)?
            .ok_or_else(|| StorageError::NotFound(*id).into())
    }

    pub fn learn(&self, newest_first: Vec<Position>) -> Result<(), DeriveError> {
        let worth_storing = newest_first.len() >= WORTH_STORING;
        let mut records = Vec::new();
        for change in newest_first.into_iter().rev() {
            let id = change.id;
            let links = self.link(change)?;
            if worth_storing {
                records.push((id.to_hex(), links.clone()));
                if records.len() >= RECORDS_PER_COMMIT {
                    self.catalog.put_fact_batch(LINKS, &std::mem::take(&mut records))?;
                }
            }
            self.remember(id, links);
        }
        if !records.is_empty() {
            self.catalog.put_fact_batch(LINKS, &records)?;
        }
        Ok(())
    }

    pub fn position(&self, id: &ObjectId) -> Result<Position, DeriveError> {
        let links = self.links(id)?;
        Ok(Position {
            id: *id,
            parents: links.parents.to_vec(),
            depth: links.depth,
        })
    }

    fn link(&self, change: Position) -> Result<Links, DeriveError> {
        let depth = change.depth;
        let on_its_own = Links {
            parents: change.parents.into(),
            depth,
            straight_to: depth,
            jump: None,
        };
        let [parent] = on_its_own.parents.as_slice() else {
            return Ok(on_its_own);
        };
        let Some(links) = self
            .recall(parent)?
            .filter(|links| links.depth.checked_add(1) == Some(depth))
        else {
            return Ok(on_its_own);
        };
        let mut jump = Jump {
            to: *parent,
            depth: links.depth,
        };
        if let Some(first) = links.jump
            && let Some(second) = self.recall(&first.to)?.and_then(|links| links.jump)
            && links.depth - first.depth == first.depth - second.depth
        {
            jump = second;
        }
        Ok(Links {
            straight_to: links.straight_to,
            jump: Some(jump),
            ..on_its_own
        })
    }

    fn descend(&self, from: &ObjectId, depth: u64) -> Result<ObjectId, DeriveError> {
        let mut current = *from;
        loop {
            let links = self.links(&current)?;
            if links.depth <= depth {
                return Ok(current);
            }
            current = match (links.jump, links.parents.first()) {
                (Some(jump), _) if jump.depth >= depth => jump.to,
                (_, Some(parent)) => *parent,
                _ => return Ok(current),
            };
        }
    }

    pub fn is_ancestor(&self, older: &ObjectId, newer: &ObjectId) -> Result<bool, DeriveError> {
        if older == newer {
            return Ok(true);
        }
        let target = self.links(older)?.depth;
        let mut seen = HashSet::from([*newer]);
        let mut waiting = vec![*newer];
        while let Some(current) = waiting.pop() {
            if current == *older {
                return Ok(true);
            }
            let links = self.links(&current)?;
            if links.depth <= target {
                continue;
            }
            let goal = target.max(links.straight_to);
            let below = if goal < links.depth {
                SmallVec::from_elem(self.descend(&current, goal)?, 1)
            } else {
                links.parents.clone()
            };
            for next in below {
                if next == *older {
                    return Ok(true);
                }
                if seen.insert(next) {
                    waiting.push(next);
                }
            }
        }
        Ok(false)
    }

    fn newest_shared_on_line(
        &self,
        line: &ObjectId,
        other: &ObjectId,
    ) -> Result<Option<ObjectId>, DeriveError> {
        if self.is_ancestor(line, other)? {
            return Ok(Some(*line));
        }
        let end = self.links(line)?.straight_to;
        let bottom = self.descend(line, end)?;
        if bottom == *line || !self.is_ancestor(&bottom, other)? {
            return Ok(None);
        }
        let mut current = *line;
        loop {
            let links = self.links(&current)?;
            if let Some(jump) = links.jump
                && jump.depth > end
                && !self.is_ancestor(&jump.to, other)?
            {
                current = jump.to;
                continue;
            }
            let Some(parent) = links.parents.first() else {
                return Ok(None);
            };
            if self.is_ancestor(parent, other)? {
                return Ok(Some(*parent));
            }
            current = *parent;
        }
    }

    pub fn merge_bases(
        &self,
        left: &ObjectId,
        right: &ObjectId,
    ) -> Result<Vec<ObjectId>, DeriveError> {
        const LEFT: u8 = 1;
        const RIGHT: u8 = 2;
        const BOTH: u8 = LEFT | RIGHT;
        const BELOW_BASE: u8 = 4;
        for (line, other) in [(left, right), (right, left)] {
            if let Some(shared) = self.newest_shared_on_line(line, other)? {
                return Ok(vec![shared]);
            }
        }
        let mut reached = HashMap::from([(*left, LEFT), (*right, RIGHT)]);
        let mut live = HashSet::from([*left, *right]);
        let mut queue = BinaryHeap::from([
            (self.links(left)?.depth, *left),
            (self.links(right)?.depth, *right),
        ]);
        let mut bases = Vec::new();
        while !live.is_empty()
            && let Some((_, current)) = queue.pop()
        {
            live.remove(&current);
            let mut marks = reached.get(&current).copied().unwrap_or(0);
            if marks == BOTH {
                bases.push(current);
                marks |= BELOW_BASE;
            }
            for parent in &self.links(&current)?.parents {
                let known = reached.get(parent).copied();
                let merged = marks | known.unwrap_or(0);
                reached.insert(*parent, merged);
                if known.is_none() {
                    queue.push((self.links(parent)?.depth, *parent));
                }
                if merged & BELOW_BASE != 0 {
                    live.remove(parent);
                } else {
                    live.insert(*parent);
                }
            }
        }
        Ok(bases)
    }
}
