use crate::blame::BlameOf;
use crate::copies::CopiesOf;
use crate::path_history::HistoryOf;
use crate::path_index::PathIndex;
use crate::search::ContentIndex;
use crate::tree::DerivedRecord;
use crate::{DerivationEngine, DeriveError};
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use oaktree_core::ObjectKind;
use oaktree_crypto::ObjectId;
use oaktree_storage::{DerivedSlot, StorageError};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};

const SAVE_EVERY: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    AfterLanding,
    OnDemand,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Wanted {
    pub of: ObjectId,
    pub key: String,
}

impl Wanted {
    pub fn plain(of: ObjectId) -> Self {
        Self {
            of,
            key: String::new(),
        }
    }
}

pub struct Plan<P> {
    pub known: P,
    pub needs: Vec<Wanted>,
}

pub struct Made {
    pub id: ObjectId,
    pub parts: Vec<ObjectId>,
}

impl Made {
    pub fn whole(id: ObjectId) -> Self {
        Self {
            id,
            parts: Vec::new(),
        }
    }
}

pub trait Stage {
    fn take_pending(&mut self) -> Vec<(ObjectKind, Vec<u8>)>;
}

impl Stage for Vec<(ObjectKind, Vec<u8>)> {
    fn take_pending(&mut self) -> Self {
        std::mem::take(self)
    }
}

pub trait Derived {
    const SLOT: DerivedSlot;
    const WHEN: When;
    type Known;
    type Stage<'a>: Stage;

    fn stage(engine: &DerivationEngine) -> Self::Stage<'_>;

    fn after_landing(
        _: &DerivationEngine,
        _before: Option<&ObjectId>,
        _tree: &ObjectId,
        change: &ObjectId,
    ) -> Result<Vec<Wanted>, DeriveError> {
        Ok(vec![Wanted::plain(*change)])
    }

    fn plan(
        engine: &DerivationEngine,
        wanted: &Wanted,
    ) -> Result<Plan<Self::Known>, DeriveError>;

    fn make(
        engine: &DerivationEngine,
        stage: &mut Self::Stage<'_>,
        wanted: &Wanted,
        known: Self::Known,
        from: &[ObjectId],
    ) -> Result<Made, DeriveError>;
}

type Answer = Option<Result<ObjectId, String>>;
type Place = (DerivedSlot, Wanted);

struct Gate {
    answer: Mutex<Answer>,
    given: Condvar,
}

#[derive(Default)]
pub struct UnderWay(DashMap<Place, Arc<Gate>>);

struct Turn<'a> {
    under_way: &'a UnderWay,
    place: Place,
    gate: Arc<Gate>,
    answer: Answer,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let answer = self.answer.take().unwrap_or_else(|| Err("it stopped early".to_string()));
        *self.gate.answer.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer);
        self.gate.given.notify_all();
        self.under_way.0.remove(&self.place);
    }
}

impl UnderWay {
    fn once(
        &self,
        place: Place,
        work: impl FnOnce() -> Result<ObjectId, DeriveError>,
    ) -> Result<ObjectId, DeriveError> {
        let gate = match self.0.entry(place.clone()) {
            Entry::Occupied(held) => {
                let gate = Arc::clone(held.get());
                drop(held);
                let answer = gate.answer.lock().unwrap_or_else(|e| e.into_inner());
                let given = gate
                    .given
                    .wait_while(answer, |answer| answer.is_none())
                    .unwrap_or_else(|e| e.into_inner());
                return match given.as_ref() {
                    Some(Ok(id)) => Ok(*id),
                    Some(Err(reason)) => {
                        Err(StorageError::StoreUnavailable(reason.clone()).into())
                    }
                    None => Err(DeriveError::PathNotFound(place.1.key)),
                };
            }
            Entry::Vacant(free) => {
                let gate = Arc::new(Gate {
                    answer: Mutex::new(None),
                    given: Condvar::new(),
                });
                free.insert(Arc::clone(&gate));
                gate
            }
        };
        let mut turn = Turn {
            under_way: self,
            place,
            gate,
            answer: None,
        };
        let result = work();
        turn.answer = Some(result.as_ref().copied().map_err(ToString::to_string));
        result
    }
}

enum Step<P> {
    Look(Wanted),
    Make(Wanted, P, Vec<Wanted>),
}

impl DerivationEngine {
    pub fn derive<D: Derived>(&self, wanted: Wanted) -> Result<ObjectId, DeriveError> {
        if let Some(held) = self.held::<D>(&wanted)? {
            return Ok(held);
        }
        self.under_way.once((D::SLOT, wanted.clone()), || {
            self.derive_each::<D>(std::slice::from_ref(&wanted))?
                .pop()
                .ok_or(DeriveError::PathNotFound(wanted.key))
        })
    }

    pub fn get_ready(
        &self,
        before: Option<&ObjectId>,
        change: &ObjectId,
    ) -> Result<(), DeriveError> {
        let tree = self.derive_tree_manifest(change)?;
        let before = before.map(|id| self.derive_tree_manifest(id)).transpose()?;
        let landed = (before.as_ref(), &tree, change);
        self.after_landing::<HistoryOf>(landed)?;
        self.after_landing::<PathIndex>(landed)?;
        self.after_landing::<ContentIndex>(landed)?;
        self.after_landing::<CopiesOf>(landed)?;
        self.after_landing::<BlameOf>(landed)
    }

    fn after_landing<D: Derived>(
        &self,
        (before, tree, change): (Option<&ObjectId>, &ObjectId, &ObjectId),
    ) -> Result<(), DeriveError> {
        if D::WHEN == When::AfterLanding {
            self.derive_each::<D>(&D::after_landing(self, before, tree, change)?)?;
        }
        Ok(())
    }

    fn held<D: Derived>(&self, wanted: &Wanted) -> Result<Option<ObjectId>, DeriveError> {
        Ok(self.catalog().get_derived(D::SLOT, &wanted.of, &wanted.key)?)
    }

    pub fn derive_each<D: Derived>(&self, all: &[Wanted]) -> Result<Vec<ObjectId>, DeriveError> {
        let mut stage = D::stage(self);
        let mut done: HashMap<Wanted, ObjectId> = HashMap::new();
        let mut records: Vec<DerivedRecord> = Vec::new();
        let mut steps: Vec<Step<D::Known>> = all.iter().rev().cloned().map(Step::Look).collect();
        while let Some(step) = steps.pop() {
            match step {
                Step::Look(wanted) => {
                    if done.contains_key(&wanted) {
                        continue;
                    }
                    if let Some(held) = self.held::<D>(&wanted)? {
                        done.insert(wanted, held);
                        continue;
                    }
                    let Plan { known, needs } = D::plan(self, &wanted)?;
                    steps.push(Step::Make(wanted, known, needs.clone()));
                    steps.extend(needs.into_iter().map(Step::Look));
                }
                Step::Make(wanted, known, needs) => {
                    let from = needs
                        .iter()
                        .map(|need| done.get(need).copied())
                        .collect::<Option<Vec<ObjectId>>>()
                        .ok_or_else(|| DeriveError::PathNotFound(wanted.key.clone()))?;
                    let Made { id, parts } = D::make(self, &mut stage, &wanted, known, &from)?;
                    let parts = parts.into_iter().filter(|part| *part != id);
                    records.extend(parts.map(|part| (D::SLOT, wanted.of, part.to_hex(), part)));
                    records.push((D::SLOT, wanted.of, wanted.key.clone(), id));
                    done.insert(wanted, id);
                    if records.len() >= SAVE_EVERY {
                        self.keep(&mut stage, &mut records)?;
                    }
                }
            }
        }
        self.keep(&mut stage, &mut records)?;
        all.iter()
            .map(|wanted| done.get(wanted).copied())
            .collect::<Option<Vec<ObjectId>>>()
            .ok_or_else(|| DeriveError::PathNotFound(String::new()))
    }

    fn keep(
        &self,
        stage: &mut impl Stage,
        records: &mut Vec<DerivedRecord>,
    ) -> Result<(), DeriveError> {
        let pending = stage.take_pending();
        if !pending.is_empty() {
            self.cas().put_batch(&pending)?;
        }
        if !records.is_empty() {
            self.catalog().put_derived_batch(records)?;
            records.clear();
        }
        Ok(())
    }
}
