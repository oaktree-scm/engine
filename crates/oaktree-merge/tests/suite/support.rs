use oaktree_core::{Changeset, FileMode, FileMutation, RepoPath};
use oaktree_crypto::{KeyRing, KeySet, ObjectId};
use oaktree_derive::{DerivationEngine, TreeManifestEngine};
use oaktree_merge::{LandCandidate, LandOutcome, LandReceipt, LandRequest, LandingCoordinator, LandingPolicy};
use oaktree_storage::{MvccCatalog, RefCasRequest, SegmentCas, SegmentCasConfig};
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;
use tempfile::TempDir;

pub type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
pub type Files = BTreeMap<String, String>;

pub const REPO: &str = "acme/core";
pub const MAIN: &str = "heads/main";

pub struct Fixture {
    pub engine: Arc<DerivationEngine>,
    pub keys: Arc<KeyRing>,
    pub coordinator: Arc<LandingCoordinator>,
    _dir: TempDir,
}

pub fn single(target_ref: &str, changeset: Changeset, principal: &str) -> LandRequest {
    LandRequest {
        repo_ns: REPO.to_string(),
        target_ref: target_ref.to_string(),
        starts_at: None,
        stack: vec![LandCandidate {
            changeset,
            author_public_key: None,
            is_vouched: false,
        }],
        principal: principal.to_string(),
        landed_at_ns: 0,
        dry_run: false,
        attachment: None,
    }
}

pub enum Edit<'a> {
    Write(&'a str, &'a str),
    Remove(&'a str),
}

impl Fixture {
    pub fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let config = SegmentCasConfig {
            sync_writes: false,
            ..SegmentCasConfig::default()
        };
        let cas = Arc::new(SegmentCas::open(dir.path().join("cas"), config)?);
        let catalog = Arc::new(MvccCatalog::open(dir.path().join("catalog.redb"))?);
        let engine = Arc::new(DerivationEngine::new(cas, catalog));
        let keys = Arc::new(KeyRing::new(vec![Arc::new(KeySet::generate(1, 0)?)])?);
        let coordinator = Arc::new(LandingCoordinator::new(
            Arc::clone(&engine),
            Arc::clone(&keys),
            LandingPolicy::default(),
        ));
        Ok(Self {
            engine,
            keys,
            coordinator,
            _dir: dir,
        })
    }

    pub fn changeset(&self, parents: &[ObjectId], edits: &[Edit<'_>]) -> TestResult<Changeset> {
        let mut mutations = BTreeMap::new();
        for edit in edits {
            match edit {
                Edit::Write(path, text) => {
                    mutations.insert(
                        RepoPath::new(path)?,
                        FileMutation::Upsert {
                            blob_id: self.engine.cas().put_blob_bytes(text.as_bytes())?,
                            mode: FileMode::Regular,
                            size: text.len() as u64,
                        },
                    );
                }
                Edit::Remove(path) => {
                    mutations.insert(RepoPath::new(path)?, FileMutation::Delete);
                }
            }
        }
        Ok(Changeset {
            depth: self.engine.depth_above(parents)?,
            parents: parents.iter().copied().collect(),
            author: "alice".to_string(),
            author_key_id: [0u8; 16],
            timestamp_ns: 1,
            message: "change".to_string(),
            metadata: BTreeMap::new(),
            mutations,
            signature: None,
        })
    }

    pub fn commit(&self, parents: &[ObjectId], edits: &[Edit<'_>]) -> TestResult<ObjectId> {
        let changeset = self.changeset(parents, edits)?;
        Ok(self.engine.cas().put_changeset(&changeset)?)
    }

    pub fn land(&self, changeset: Changeset) -> TestResult<LandOutcome> {
        Ok(self
            .coordinator
            .land(single(MAIN, changeset, "alice"))?)
    }

    pub fn land_edits(&self, parents: &[ObjectId], edits: &[Edit<'_>]) -> TestResult<ObjectId> {
        Ok(landed(self.land(self.changeset(parents, edits)?)?)?.landed_changeset_id)
    }

    pub fn move_main(&self, from: ObjectId, to: ObjectId) -> TestResult {
        self.engine.catalog().compare_and_swap_ref(RefCasRequest {
            repo_ns: REPO,
            ref_name: MAIN,
            expected: Some(from),
            new_target: Some(to),
            principal: "alice",
            timestamp_ns: 1,
            reason: "test",
        })?;
        Ok(())
    }

    pub fn files(&self, changeset: &ObjectId) -> TestResult<Files> {
        let tree = self.engine.derive_tree_manifest(changeset)?;
        TreeManifestEngine::enumerate(self.engine.cas(), &tree, &oaktree_derive::View::default())?
            .into_iter()
            .map(|(path, file)| {
                let bytes = self.engine.cas().get_blob_bytes(&file.blob_id)?;
                Ok((path.to_string(), String::from_utf8(bytes)?))
            })
            .collect()
    }
}

pub fn landed(outcome: LandOutcome) -> TestResult<LandReceipt> {
    match outcome {
        LandOutcome::Landed(receipt) => Ok(receipt),
        other => Err(format!("expected a landing, got {other:?}").into()),
    }
}

pub fn files(pairs: &[(&str, &str)]) -> Files {
    pairs
        .iter()
        .map(|(p, t)| ((*p).to_string(), (*t).to_string()))
        .collect()
}
