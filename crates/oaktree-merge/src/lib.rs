pub mod bisect;
pub mod landing;
pub mod replay;
mod shared_base;
mod stack;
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
    ConflictHunk, TextMergeOptions, TextMergeResult, has_conflict_markers,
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
