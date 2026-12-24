use crate::MergeError;
use crate::replay::{LandCandidate, Replayer, StackRejection, StagedChangeset, validate_candidate};
use crate::three_way::PathConflict;
use dashmap::DashMap;
use oaktree_core::{Changeset, RepoPath};
use oaktree_crypto::{HybridPublicKey, HybridSignature, KeyRing, ObjectId};
use oaktree_derive::{DerivationEngine, DerivedRecord};
use oaktree_storage::freshness::renew;
use oaktree_storage::{ObjectKind, RefCasRequest, StorageError, Transaction};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const LAND_RECEIPT_DOMAIN: &[u8] = b"oaktree.land.receipt.v2";
const MAX_REF_RACE_RETRIES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingPolicy {
    pub allow_path_automerge: bool,
    pub allow_hunk_automerge: bool,
    #[serde(default)]
    pub allow_additive_block_automerge: bool,
    pub fenced_prefixes: Vec<RepoPath>,
    pub require_pq_signature: bool,
    pub group_commit_window_us: u64,
    pub max_batch_size: usize,
}

impl Default for LandingPolicy {
    fn default() -> Self {
        Self {
            allow_path_automerge: true,
            allow_hunk_automerge: true,
            allow_additive_block_automerge: false,
            fenced_prefixes: Vec::new(),
            require_pq_signature: false,
            group_commit_window_us: 250,
            max_batch_size: 128,
        }
    }
}

pub struct Landed<'a> {
    pub stack: &'a [LandedChangeset],
    pub objects: &'a [ObjectId],
    pub tree_id: ObjectId,
    pub parent: Option<ObjectId>,
}

pub type Attachment =
    Arc<dyn Fn(&mut Transaction, &Landed<'_>) -> Result<(), MergeError> + Send + Sync>;

#[derive(Clone)]
pub struct LandRequest {
    pub repo_ns: String,
    pub target_ref: String,
    pub starts_at: Option<ObjectId>,
    pub stack: Vec<LandCandidate>,
    pub principal: String,
    pub landed_at_ns: i64,
    pub dry_run: bool,
    pub attachment: Option<Attachment>,
}

impl std::fmt::Debug for LandRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LandRequest")
            .field("repo_ns", &self.repo_ns)
            .field("target_ref", &self.target_ref)
            .field("changesets", &self.stack.len())
            .finish_non_exhaustive()
    }
}

impl LandRequest {
    pub fn single(
        repo_ns: impl Into<String>,
        target_ref: impl Into<String>,
        changeset: Changeset,
        author_public_key: Option<HybridPublicKey>,
        principal: impl Into<String>,
    ) -> Self {
        Self {
            repo_ns: repo_ns.into(),
            target_ref: target_ref.into(),
            starts_at: None,
            stack: vec![LandCandidate {
                changeset,
                author_public_key,
            }],
            principal: principal.into(),
            landed_at_ns: 0,
            dry_run: false,
            attachment: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandedChangeset {
    pub submitted_id: ObjectId,
    pub landed_id: ObjectId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LandReceipt {
    pub repo_ns: String,
    pub target_ref: String,
    pub landed_changeset_id: ObjectId,
    pub landed_stack: Vec<LandedChangeset>,
    pub tree_manifest_id: ObjectId,
    pub oplog_seq: u64,
    pub auto_rebased: bool,
    pub batch_size: usize,
    pub server_signature: HybridSignature,
}

impl LandReceipt {
    pub fn signing_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(160 + self.landed_stack.len() * 64);
        for text in [&self.repo_ns, &self.target_ref] {
            out.extend_from_slice(text.as_bytes());
            out.push(0);
        }
        out.extend_from_slice(self.landed_changeset_id.as_bytes());
        out.extend_from_slice(self.tree_manifest_id.as_bytes());
        out.extend_from_slice(&self.oplog_seq.to_le_bytes());
        for item in &self.landed_stack {
            out.extend_from_slice(item.submitted_id.as_bytes());
            out.extend_from_slice(item.landed_id.as_bytes());
        }
        out
    }

    pub fn verify(&self, authority: &HybridPublicKey) -> Result<(), MergeError> {
        Ok(authority.verify(
            LAND_RECEIPT_DOMAIN,
            &self.signing_bytes(),
            &self.server_signature,
        )?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LandOutcome {
    Landed(LandReceipt),
    DryRunReady {
        predicted_parent: Option<ObjectId>,
        would_auto_rebase: bool,
        touched_paths: usize,
    },
    Conflicted {
        current_tip: Option<ObjectId>,
        conflicts: Vec<PathConflict>,
        fence_violation: Option<String>,
    },
}

type LandResult = Result<LandOutcome, MergeError>;

enum Turn {
    Waiting,
    Lead,
    Done(Box<LandResult>),
}

struct Ticket {
    turn: Mutex<Turn>,
    changed: Condvar,
}

impl Ticket {
    fn new() -> Self {
        Self {
            turn: Mutex::new(Turn::Waiting),
            changed: Condvar::new(),
        }
    }

    fn set(&self, turn: Turn) {
        *self.turn.lock().unwrap_or_else(|e| e.into_inner()) = turn;
        self.changed.notify_all();
    }

    fn wait(&self) -> Turn {
        let mut turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match std::mem::replace(&mut *turn, Turn::Waiting) {
                Turn::Waiting => {
                    turn = self.changed.wait(turn).unwrap_or_else(|e| e.into_inner());
                }
                ready => return ready,
            }
        }
    }
}

struct QueuedJob {
    request: LandRequest,
    policy: LandingPolicy,
    ticket: Arc<Ticket>,
}

#[derive(Default)]
struct QueueState {
    led: bool,
    jobs: VecDeque<QueuedJob>,
}

#[derive(Default)]
struct BranchQueue {
    state: Mutex<QueueState>,
    arrived: Condvar,
}

pub struct LandingCoordinator {
    engine: Arc<DerivationEngine>,
    keys: Arc<KeyRing>,
    default_policy: LandingPolicy,
    queues: DashMap<(String, String), Arc<BranchQueue>>,
}

impl LandingCoordinator {
    pub fn new(
        engine: Arc<DerivationEngine>,
        keys: Arc<KeyRing>,
        default_policy: LandingPolicy,
    ) -> Self {
        Self {
            engine,
            keys,
            default_policy,
            queues: DashMap::new(),
        }
    }

    pub fn engine(&self) -> &Arc<DerivationEngine> {
        &self.engine
    }

    pub fn active_branch_queues(&self) -> usize {
        self.queues.len()
    }

    pub fn land(&self, request: LandRequest) -> LandResult {
        self.land_with_policy(request, &self.default_policy)
    }

    pub fn land_with_policy(&self, request: LandRequest, policy: &LandingPolicy) -> LandResult {
        for candidate in &request.stack {
            validate_candidate(self.engine.cas(), candidate, policy)?;
        }
        if request.dry_run {
            return self.predict(&request, policy);
        }

        let key = (request.repo_ns.clone(), request.target_ref.clone());
        let queue = Arc::clone(&self.queues.entry(key.clone()).or_default());
        let ticket = Arc::new(Ticket::new());
        let leads = {
            let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
            state.jobs.push_back(QueuedJob {
                request,
                policy: policy.clone(),
                ticket: Arc::clone(&ticket),
            });
            let leads = !state.led;
            state.led = true;
            leads
        };
        queue.arrived.notify_all();
        if leads {
            self.lead_one_batch(&key, &queue);
        }
        loop {
            match ticket.wait() {
                Turn::Done(result) => return *result,
                Turn::Lead | Turn::Waiting => self.lead_one_batch(&key, &queue),
            }
        }
    }

    fn lead_one_batch(&self, key: &(String, String), queue: &Arc<BranchQueue>) {
        let batch = collect_batch(queue);
        renew();
        let results = catch_unwind(AssertUnwindSafe(|| self.land_batch(key, &batch)))
            .unwrap_or_else(|_| {
                batch
                    .iter()
                    .map(|_| {
                        Err(MergeError::Coordination(
                            "landing failed unexpectedly".to_string(),
                        ))
                    })
                    .collect()
            });
        for (job, result) in batch.iter().zip(results) {
            job.ticket.set(Turn::Done(Box::new(result)));
        }
        let next = {
            let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
            let next = state.jobs.front().map(|j| Arc::clone(&j.ticket));
            state.led = next.is_some();
            next
        };
        match next {
            Some(ticket) => ticket.set(Turn::Lead),
            None => {
                self.queues.remove_if(key, |_, held| {
                    let state = held.state.lock().unwrap_or_else(|e| e.into_inner());
                    !state.led && state.jobs.is_empty()
                });
            }
        }
    }

    fn predict(&self, request: &LandRequest, policy: &LandingPolicy) -> LandResult {
        let tip = self
            .engine
            .catalog()
            .get_ref(&request.repo_ns, &request.target_ref)?;
        let mut replayer = Replayer::new(&self.engine, tip.or(request.starts_at))?;
        Ok(
            match replayer.replay(&request.stack, policy, &self.keys)? {
                Ok(staged) => LandOutcome::DryRunReady {
                    predicted_parent: tip,
                    would_auto_rebase: staged.iter().any(|s| s.replayed),
                    touched_paths: staged
                        .iter()
                        .flat_map(|s| s.changeset.mutations.keys())
                        .collect::<std::collections::BTreeSet<_>>()
                        .len(),
                },
                Err(rejection) => conflicted(tip, rejection),
            },
        )
    }

    fn land_batch(&self, key: &(String, String), batch: &[QueuedJob]) -> Vec<LandResult> {
        for _ in 0..MAX_REF_RACE_RETRIES {
            match self.try_land_batch(key, batch) {
                Ok(results) => return results,
                Err(MergeError::Storage(StorageError::CasMismatch { .. })) => {}
                Err(e) if batch.len() == 1 => return vec![Err(e)],
                Err(_) => {
                    return batch
                        .iter()
                        .flat_map(|job| self.land_batch(key, std::slice::from_ref(job)))
                        .collect();
                }
            }
        }
        batch
            .iter()
            .map(|_| {
                Err(MergeError::Coordination(
                    "the branch kept moving; retry the landing".to_string(),
                ))
            })
            .collect()
    }

    fn remember(
        &self,
        staged: &[StagedChangeset],
        records: &[DerivedRecord],
    ) -> Result<(), MergeError> {
        self.engine.learn(staged.iter().map(StagedChangeset::position).collect())?;
        Ok(self.engine.catalog().put_derived_batch(records)?)
    }

    fn try_land_batch(
        &self,
        key: &(String, String),
        batch: &[QueuedJob],
    ) -> Result<Vec<LandResult>, MergeError> {
        let (repo_ns, target_ref) = key;
        let tip = self.engine.catalog().get_ref(repo_ns, target_ref)?;
        let start = tip.or_else(|| batch.iter().find_map(|job| job.request.starts_at));
        let mut replayer = Replayer::new(&self.engine, start)?;
        let mut results: Vec<Option<LandResult>> = Vec::with_capacity(batch.len());
        let mut staged: Vec<StagedChangeset> = Vec::new();
        let mut landed: Vec<(usize, PreparedStack)> = Vec::new();
        for (index, job) in batch.iter().enumerate() {
            match replayer.replay(&job.request.stack, &job.policy, &self.keys) {
                Ok(Ok(items)) => {
                    landed.push((index, PreparedStack::of(&items)?));
                    staged.extend(items);
                    results.push(None);
                }
                Ok(Err(rejection)) => results.push(Some(Ok(conflicted(tip, rejection)))),
                Err(e) => results.push(Some(Err(e))),
            }
        }
        if !staged.is_empty() {
            let steps: Vec<LandingStep<'_>> = landed
                .iter()
                .map(|(job, stack)| LandingStep {
                    stack,
                    principal: &batch[*job].request.principal,
                    landed_at_ns: batch[*job].request.landed_at_ns,
                    attachment: batch[*job].request.attachment.as_ref(),
                })
                .collect();
            let (mut objects, records) = replayer.finish(&staged);
            objects.extend(original_objects(
                landed.iter().flat_map(|(job, _)| &batch[*job].request.stack),
                &staged,
            ));
            let object_ids = self.engine.cas().put_batch(&objects)?;
            let target = LandingTarget {
                repo_ns,
                target_ref,
                expected_tip: tip,
            };
            let receipts = self.commit(target, &steps, &object_ids)?;
            if let Err(error) = self.remember(&staged, &records) {
                tracing::debug!(%error, "what a landing derived will be worked out again");
            }
            for ((job, _), receipt) in landed.iter().zip(receipts) {
                results[*job] = Some(Ok(LandOutcome::Landed(receipt)));
            }
        }
        Ok(results
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| {
                    Err(MergeError::Coordination(
                        "landing produced no result".to_string(),
                    ))
                })
            })
            .collect())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedStack {
    pub changes: Vec<LandedChangeset>,
    pub head: ObjectId,
    pub tree: ObjectId,
}

impl PreparedStack {
    fn of(staged: &[StagedChangeset]) -> Result<Self, MergeError> {
        let last = staged
            .last()
            .ok_or_else(|| MergeError::InvalidStack("the stack is empty".to_string()))?;
        Ok(Self {
            changes: staged
                .iter()
                .map(|item| LandedChangeset {
                    submitted_id: item.original_id,
                    landed_id: item.changeset_id,
                })
                .collect(),
            head: last.changeset_id,
            tree: last.tree_id,
        })
    }
}

pub struct Prepared {
    pub stacks: Vec<Result<PreparedStack, StackRejection>>,
    pub objects: Vec<ObjectId>,
    pub records: Vec<DerivedRecord>,
}

pub struct LandingTarget<'a> {
    pub repo_ns: &'a str,
    pub target_ref: &'a str,
    pub expected_tip: Option<ObjectId>,
}

pub struct LandingStep<'a> {
    pub stack: &'a PreparedStack,
    pub principal: &'a str,
    pub landed_at_ns: i64,
    pub attachment: Option<&'a Attachment>,
}

fn original_objects<'a>(
    candidates: impl Iterator<Item = &'a LandCandidate>,
    staged: &[StagedChangeset],
) -> Vec<(ObjectKind, Vec<u8>)> {
    candidates
        .zip(staged)
        .filter(|(_, s)| s.replayed)
        .map(|(c, _)| (ObjectKind::Changeset, c.changeset.encode_canonical()))
        .collect()
}

impl LandingCoordinator {
    pub fn prepare(
        &self,
        onto: Option<ObjectId>,
        stacks: &[Vec<LandCandidate>],
        policy: &LandingPolicy,
    ) -> Result<Prepared, MergeError> {
        let mut replayer = Replayer::new(&self.engine, onto)?;
        let mut results = Vec::with_capacity(stacks.len());
        let mut staged: Vec<StagedChangeset> = Vec::new();
        let mut candidates: Vec<&LandCandidate> = Vec::new();
        for stack in stacks {
            let replayed = stack
                .iter()
                .try_for_each(|item| validate_candidate(self.engine.cas(), item, policy))
                .and_then(|()| replayer.replay(stack, policy, &self.keys));
            results.push(match replayed {
                Ok(Ok(items)) => {
                    let prepared = PreparedStack::of(&items)?;
                    staged.extend(items);
                    candidates.extend(stack);
                    Ok(prepared)
                }
                Ok(Err(rejection)) => Err(rejection),
                Err(
                    error @ (MergeError::InvalidStack(_)
                    | MergeError::SignatureRequired
                    | MergeError::Crypto(_)
                    | MergeError::Core(_)),
                ) => Err(StackRejection::because(&error.to_string())),
                Err(other) => return Err(other),
            });
        }
        let (mut objects, records) = replayer.finish(&staged);
        objects.extend(original_objects(candidates.into_iter(), &staged));
        Ok(Prepared {
            stacks: results,
            objects: self.engine.cas().put_batch(&objects)?,
            records,
        })
    }

    pub fn land_prepared(
        &self,
        target: LandingTarget<'_>,
        steps: &[LandingStep<'_>],
    ) -> Result<Vec<LandReceipt>, MergeError> {
        self.commit(target, steps, &[])
    }

    fn commit(
        &self,
        target: LandingTarget<'_>,
        steps: &[LandingStep<'_>],
        object_ids: &[ObjectId],
    ) -> Result<Vec<LandReceipt>, MergeError> {
        let (engine, keys) = (&self.engine, &self.keys);
        let (last_moves, committed) = engine.catalog().transact(|tx| -> Result<_, MergeError> {
            let mut tip = target.expected_tip;
            let mut last_moves = Vec::with_capacity(steps.len());
            for step in steps {
                let parent = tip;
                let mut last_move = None;
                for item in &step.stack.changes {
                    last_move = Some(tx.move_ref(RefCasRequest {
                        repo_ns: target.repo_ns,
                        ref_name: target.target_ref,
                        expected: tip,
                        new_target: Some(item.landed_id),
                        principal: step.principal,
                        timestamp_ns: step.landed_at_ns,
                        reason: "land",
                    })?);
                    tip = Some(item.landed_id);
                }
                if let Some(attachment) = step.attachment {
                    attachment(
                        tx,
                        &Landed {
                            stack: &step.stack.changes,
                            objects: object_ids,
                            tree_id: step.stack.tree,
                            parent,
                        },
                    )?;
                }
                last_moves.push(last_move);
            }
            Ok(last_moves)
        })?;
        let mut unsigned = Vec::with_capacity(steps.len());
        for (step, last_move) in steps.iter().zip(last_moves) {
            let Some(moved) = last_move else {
                return Err(MergeError::Coordination(
                    "landing log is incomplete".to_string(),
                ));
            };
            unsigned.push(LandReceipt {
                repo_ns: target.repo_ns.to_string(),
                target_ref: target.target_ref.to_string(),
                landed_changeset_id: step.stack.head,
                landed_stack: step.stack.changes.clone(),
                tree_manifest_id: step.stack.tree,
                oplog_seq: committed.sequences[moved.0],
                auto_rebased: step.stack.changes.iter().any(|c| c.submitted_id != c.landed_id),
                batch_size: steps.len(),
                server_signature: HybridSignature {
                    key_id: [0u8; 16],
                    ed25519_sig: Vec::new(),
                    ml_dsa_65_sig: Vec::new(),
                },
            });
        }
        let sign = |mut receipt: LandReceipt| {
                receipt.server_signature =
                    keys.sign(LAND_RECEIPT_DOMAIN, &receipt.signing_bytes());
                receipt
        };
        Ok(match unsigned.len() {
            0 | 1 => unsigned.into_iter().map(sign).collect(),
            _ => unsigned.into_par_iter().map(sign).collect(),
        })
    }
}

fn conflicted(tip: Option<ObjectId>, rejection: StackRejection) -> LandOutcome {
    LandOutcome::Conflicted {
        current_tip: tip,
        conflicts: rejection.conflicts,
        fence_violation: rejection.reason,
    }
}

fn collect_batch(queue: &BranchQueue) -> Vec<QueuedJob> {
    let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
    let (window, limit) = state
        .jobs
        .front()
        .map(|j| {
            (
                j.policy.group_commit_window_us,
                j.policy.max_batch_size.max(1),
            )
        })
        .unwrap_or((0, 1));
    let deadline = Instant::now() + Duration::from_micros(window);
    while state.jobs.len() < limit {
        let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        state = queue
            .arrived
            .wait_timeout(state, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    let take = state.jobs.len().min(limit);
    state.jobs.drain(..take).collect()
}
