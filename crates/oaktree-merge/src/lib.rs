pub mod bisect;
pub mod landing;
pub mod replay;
pub mod stack;
pub mod text_merge;
pub mod three_way;

pub use bisect::{BisectStep, bisect_step};
pub use landing::{
    Attachment, LAND_RECEIPT_DOMAIN, LandOutcome, LandReceipt, LandRequest, Landed,
    LandedChangeset, LandingCoordinator, LandingPolicy, LandingStep, LandingTarget, Prepared,
    PreparedStack,
};
pub use replay::{
    LandCandidate, MAX_STACK_CHANGESETS, REPLAYED_FROM_META_KEY, StackRejection,
    validate_candidate_files,
};
pub use stack::{StackShape, base_of, touched_paths};
pub use text_merge::{
    ConflictHunk, TextMergeOptions, TextMergeResult, has_conflict_markers, merge_text_three_way,
    merge_text_three_way_opts,
};
pub use three_way::{
    ConflictedEntry, MergeOutcome, PathConflict, RebaseStackOutcome, Signer, ThreeWayMerger,
    rebase_changeset_stack,
};

#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    #[error(transparent)]
    Storage(#[from] oaktree_storage::StorageError),
    #[error("derivation error: {0}")]
    Derive(#[from] oaktree_derive::DeriveError),
    #[error("core error: {0}")]
    Core(#[from] oaktree_core::CoreError),
    #[error("crypto error: {0}")]
    Crypto(#[from] oaktree_crypto::CryptoError),
    #[error("signature required by branch landing policy")]
    SignatureRequired,
    #[error("invalid stack: {0}")]
    InvalidStack(String),
    #[error("{0}")]
    Refused(String),
    #[error("coordination failure: {0}")]
    Coordination(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use oaktree_core::{Changeset, FileMode, FileMutation, RepoPath};
    use oaktree_crypto::KeyRing;
    use oaktree_derive::{DerivationEngine, TreeManifestEngine};
    use oaktree_storage::{MvccCatalog, SegmentCas, SegmentCasConfig};
    use smallvec::SmallVec;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[test]
    fn three_way_text_merge_combines_disjoint_hunks_and_flags_overlap() {
        let base = b"fn a() {\n    1\n}\nfn b() {\n    2\n}\n";
        let ours = b"fn a() {\n    100\n}\nfn b() {\n    2\n}\n";
        let theirs = b"fn a() {\n    1\n}\nfn b() {\n    200\n}\n";
        assert_eq!(
            merge_text_three_way(base, ours, theirs),
            TextMergeResult::Clean(b"fn a() {\n    100\n}\nfn b() {\n    200\n}\n".to_vec())
        );

        let clash = b"fn a() {\n    999\n}\nfn b() {\n    2\n}\n";
        assert!(matches!(
            merge_text_three_way(base, ours, clash),
            TextMergeResult::Conflicted { .. }
        ));
    }

    #[test]
    fn parallel_agents_land_concurrently_via_group_commit_auto_rebase() -> Result<(), MergeError> {
        let mut rnd = [0u8; 8];
        let _ = oaktree_crypto::fill_random(&mut rnd);
        let dir =
            std::env::temp_dir().join(format!("oaktree_land_{:016x}", u64::from_le_bytes(rnd)));
        std::fs::create_dir_all(&dir).map_err(oaktree_storage::StorageError::Io)?;

        let cas = Arc::new(SegmentCas::open(
            dir.join("cas"),
            SegmentCasConfig::default(),
        )?);
        let catalog = Arc::new(MvccCatalog::open(dir.join("catalog.redb"))?);
        let engine = Arc::new(DerivationEngine::new(cas, catalog));
        let server_kp = Arc::new(KeyRing::single()?);
        let coordinator = Arc::new(LandingCoordinator::new(
            Arc::clone(&engine),
            Arc::clone(&server_kp),
            LandingPolicy::default(),
        ));

        let init_blob = engine.cas().put_blob_bytes(b"root\n")?;
        let mut init_muts = BTreeMap::new();
        init_muts.insert(
            RepoPath::new("README.md")?,
            FileMutation::Upsert {
                blob_id: init_blob,
                mode: FileMode::Regular,
                size: 5,
            },
        );
        let init_cs = Changeset {
            parents: SmallVec::new(),
            depth: 0,
            author: "bootstrap".to_string(),
            author_key_id: [0u8; 16],
            timestamp_ns: 1,
            message: "init".to_string(),
            metadata: BTreeMap::new(),
            mutations: init_muts,
            signature: None,
        };
        let LandOutcome::Landed(base_receipt) = coordinator.land(LandRequest::single(
            "acme/monorepo",
            "heads/main",
            init_cs,
            None,
            "bootstrap".to_string(),
        ))?
        else {
            return Err(MergeError::Coordination("bootstrap failed".to_string()));
        };

        let base_id = base_receipt.landed_changeset_id;
        let mut handles = Vec::new();
        for agent_idx in 0..32usize {
            let coord = Arc::clone(&coordinator);
            handles.push(std::thread::spawn(
                move || -> Result<LandOutcome, MergeError> {
                    let content = format!("pub const AGENT_{agent_idx}: usize = {agent_idx};\n");
                    let blob_id = coord.engine().cas().put_blob_bytes(content.as_bytes())?;
                    let mut muts = BTreeMap::new();
                    muts.insert(
                        RepoPath::new(format!("agents/agent_{agent_idx}.rs"))?,
                        FileMutation::Upsert {
                            blob_id,
                            mode: FileMode::Regular,
                            size: content.len() as u64,
                        },
                    );
                    let cs = Changeset {
                        parents: smallvec::smallvec![base_id],
                        depth: 1,
                        author: format!("agent-{agent_idx}"),
                        author_key_id: [0u8; 16],
                        timestamp_ns: 1000 + agent_idx as i64,
                        message: format!("agent {agent_idx} change"),
                        metadata: BTreeMap::new(),
                        mutations: muts,
                        signature: None,
                    };
                    coord.land(LandRequest::single(
                        "acme/monorepo",
                        "heads/main",
                        cs,
                        None,
                        format!("agent-{agent_idx}"),
                    ))
                },
            ));
        }

        for h in handles {
            let outcome = h
                .join()
                .map_err(|_| MergeError::Coordination("agent panic".to_string()))??;
            assert!(matches!(outcome, LandOutcome::Landed(_)));
        }

        let final_tip = engine
            .catalog()
            .get_ref("acme/monorepo", "heads/main")?
            .expect("main tip exists");
        let final_tree = engine.derive_tree_manifest(&final_tip)?;
        let all_files = TreeManifestEngine::enumerate(engine.cas(), &final_tree, &oaktree_derive::View::default())?;
        assert_eq!(all_files.len(), 33);
        assert_eq!(
            engine.catalog().read_oplog("acme/monorepo", 0, 100)?.len(),
            33
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn additions_combine_only_on_request_and_escaping_links_are_refused() -> Result<(), MergeError> {
        let mut rnd = [0u8; 8];
        let _ = oaktree_crypto::fill_random(&mut rnd);
        let dir =
            std::env::temp_dir().join(format!("oaktree_train_{:016x}", u64::from_le_bytes(rnd)));
        std::fs::create_dir_all(&dir).map_err(oaktree_storage::StorageError::Io)?;
        let cas = Arc::new(SegmentCas::open(
            dir.join("cas"),
            SegmentCasConfig::default(),
        )?);
        let catalog = Arc::new(MvccCatalog::open(dir.join("catalog.redb"))?);
        let engine = Arc::new(DerivationEngine::new(cas, catalog));
        let server_kp = Arc::new(KeyRing::single()?);

        let base_mod = b"pub mod core;\n";
        let a_mod = b"pub mod core;\npub mod alpha;\n";
        let b_mod = b"pub mod core;\npub mod beta;\n";
        assert_eq!(
            merge_text_three_way_opts(
                base_mod,
                a_mod,
                b_mod,
                TextMergeOptions {
                    combine_rust_additions: true,
                    ..TextMergeOptions::default()
                }
            ),
            TextMergeResult::Clean(b"pub mod core;\npub mod alpha;\npub mod beta;\n".to_vec())
        );
        assert!(matches!(
            merge_text_three_way(base_mod, a_mod, b_mod),
            TextMergeResult::Conflicted { .. }
        ));

        let coordinator = LandingCoordinator::new(
            Arc::clone(&engine),
            Arc::clone(&server_kp),
            LandingPolicy::default(),
        );
        let evil_sym = engine.cas().put_blob_bytes(b"../../etc/passwd")?;
        let mut sym_muts = BTreeMap::new();
        sym_muts.insert(
            RepoPath::new("escape_link")?,
            FileMutation::Upsert {
                blob_id: evil_sym,
                mode: FileMode::Symlink,
                size: 16,
            },
        );
        let evil_cs = Changeset {
            parents: SmallVec::new(),
            depth: 0,
            author: "attacker".to_string(),
            author_key_id: [0u8; 16],
            timestamp_ns: 1,
            message: "escape".to_string(),
            metadata: BTreeMap::new(),
            mutations: sym_muts,
            signature: None,
        };
        assert!(
            coordinator
                .land(LandRequest::single(
                    "acme/core",
                    "heads/main",
                    evil_cs,
                    None,
                    "attacker".to_string(),
                ))
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
