use crate::support::{Edit, Fixture, MAIN, REPO, TestResult, single};
use oaktree_core::{FileMode, FileMutation, RepoPath};
use oaktree_merge::{
    LandOutcome, MergeError, TextMergeOptions, TextMergeResult, merge_text_three_way_opts,
};
use std::sync::Arc;

fn merged(base: &str, ours: &str, theirs: &str, combine_rust_additions: bool) -> Option<String> {
    let options = TextMergeOptions {
        combine_rust_additions,
        ..TextMergeOptions::default()
    };
    match merge_text_three_way_opts(base.as_bytes(), ours.as_bytes(), theirs.as_bytes(), options) {
        TextMergeResult::Clean(bytes) => String::from_utf8(bytes).ok(),
        TextMergeResult::Conflicted { .. } => None,
    }
}

#[test]
fn three_way_text_merge_combines_disjoint_hunks_and_flags_overlap() {
    let text = |a: u32, b: u32| format!("fn a() {{\n    {a}\n}}\nfn b() {{\n    {b}\n}}\n");
    let (base, ours) = (text(1, 2), text(100, 2));
    assert_eq!(merged(&base, &ours, &text(1, 200), false), Some(text(100, 200)));
    assert_eq!(merged(&base, &ours, &text(999, 2), false), None);
}

#[test]
fn additions_combine_only_on_request() {
    let (base, ours) = ("pub mod core;\n", "pub mod core;\npub mod alpha;\n");
    let theirs = "pub mod core;\npub mod beta;\n";
    let both = "pub mod core;\npub mod alpha;\npub mod beta;\n";
    assert_eq!(merged(base, ours, theirs, true).as_deref(), Some(both));
    assert_eq!(merged(base, ours, theirs, false), None);
}

#[test]
fn links_that_leave_the_project_are_refused() -> TestResult {
    let fx = Fixture::new()?;
    let target = b"../../etc/passwd";
    let mut change = fx.changeset(&[], &[])?;
    let link = FileMutation::Upsert {
        blob_id: fx.engine.cas().put_blob_bytes(target)?,
        mode: FileMode::Symlink,
        size: target.len() as u64,
    };
    change.mutations.insert(RepoPath::new("escape")?, link);
    assert!(fx.coordinator.land(single(MAIN, change, "eve")).is_err());
    assert_eq!(fx.engine.catalog().get_ref(REPO, MAIN)?, None);
    Ok(())
}

#[test]
fn parallel_agents_land_concurrently_via_group_commit_auto_rebase() -> TestResult {
    const AGENTS: usize = 32;
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("README.md", "root\n")])?;
    let mut working = Vec::new();
    for agent in 0..AGENTS {
        let path = format!("agents/agent_{agent}.rs");
        let change = fx.changeset(&[base], &[Edit::Write(&path, &format!("{agent}\n"))])?;
        let coordinator = Arc::clone(&fx.coordinator);
        working.push(std::thread::spawn(move || -> Result<LandOutcome, MergeError> {
            coordinator.land(single(MAIN, change, &format!("agent-{agent}")))
        }));
    }
    for work in working {
        let outcome = work.join().map_err(|_| "an agent crashed")??;
        assert!(matches!(outcome, LandOutcome::Landed(_)));
    }
    let tip = fx.engine.catalog().get_ref(REPO, MAIN)?.ok_or("nothing landed")?;
    assert_eq!(fx.files(&tip)?.len(), AGENTS + 1);
    assert_eq!(fx.engine.catalog().read_oplog(REPO, 0, 100)?.len(), AGENTS + 1);
    Ok(())
}

#[test]
fn only_whole_and_different_items_are_combined() {
    let grown = |text: &str| format!("mod a;\n{text}");
    let together = |ours: &str, theirs: &str| merged("mod a;\n", &grown(ours), &grown(theirs), true);
    let (one, two) = ("fn one() {\n    1\n}\n", "fn two() {\n    2\n}\n");
    assert_eq!(together(one, two), Some(grown(&format!("{one}{two}"))));
    for (ours, theirs) in [
        ("fn one() {\n    1\n}\n", "fn one() {\n    2\n}\n"),
        ("#[test]\nfn one() {\n}\n", two),
        ("fn one() {\n", two),
        ("}\nfn one() {\n}\n", two),
        ("fn one();\n", two),
        ("let one = 1;\n", two),
        ("fn one() {\n}\nfn one() {\n}\n", two),
        ("impl One {\n}\n", two),
    ] {
        assert_eq!(together(ours, theirs), None, "{ours:?} was combined with {theirs:?}");
        assert_eq!(together(theirs, ours), None, "{theirs:?} was combined with {ours:?}");
    }
}
