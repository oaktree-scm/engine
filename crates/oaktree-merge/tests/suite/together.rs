use crate::support::{Edit, Fixture, MAIN, REPO, TestResult, landed, single};
use oaktree_core::{FileMode, FileMutation, RepoPath};
use oaktree_merge::{
    Attachment, LandOutcome, LandRequest, LandingPolicy, MergeError, TextMergeOptions,
    TextMergeResult, merge_text_three_way_opts,
};
use oaktree_storage::StorageError;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(20);

fn land_at_once(
    fx: &Fixture,
    attachments: Vec<Option<Attachment>>,
) -> TestResult<Vec<Result<LandOutcome, MergeError>>> {
    let policy = LandingPolicy {
        group_commit_window_us: u64::try_from(WINDOW.as_micros())?,
        max_batch_size: attachments.len(),
        ..LandingPolicy::default()
    };
    let mut working = Vec::new();
    for (index, attachment) in attachments.into_iter().enumerate() {
        let change = fx.changeset(&[], &[Edit::Write(&format!("file {index}"), "x\n")])?;
        let request = LandRequest {
            attachment,
            ..single(MAIN, change, "alice")
        };
        let (coordinator, policy) = (Arc::clone(&fx.coordinator), policy.clone());
        working.push(std::thread::spawn(move || coordinator.land_with_policy(request, &policy)));
    }
    let done = working.into_iter().map(std::thread::JoinHandle::join);
    done.map(|one| one.map_err(|_| "a landing crashed".into())).collect()
}

#[test]
fn landings_that_arrive_together_are_kept_together() -> TestResult {
    let fx = Fixture::new()?;
    let began = Instant::now();
    for outcome in land_at_once(&fx, vec![None; 3])? {
        assert_eq!(landed(outcome?)?.batch_size, 3);
    }
    assert!(began.elapsed() < WINDOW, "a full batch waited for more");
    let tip = fx.engine.catalog().get_ref(REPO, MAIN)?.ok_or("nothing landed")?;
    assert_eq!(fx.files(&tip)?.len(), 3);
    Ok(())
}

#[test]
fn one_landing_that_cannot_be_kept_does_not_take_the_others_down() -> TestResult {
    let fx = Fixture::new()?;
    let broken: Attachment =
        Arc::new(|_, _| Err(MergeError::Coordination("this one cannot be kept".to_string())));
    let outcomes = land_at_once(&fx, vec![None, Some(broken), None])?;
    for (index, outcome) in outcomes.into_iter().enumerate() {
        match outcome {
            Err(MergeError::Coordination(why)) if index == 1 => {
                assert_eq!(why, "this one cannot be kept");
            }
            outcome => {
                assert_ne!(index, 1, "what could not be kept was kept");
                assert_eq!(landed(outcome?)?.batch_size, 1);
            }
        }
    }
    let tip = fx.engine.catalog().get_ref(REPO, MAIN)?.ok_or("nothing landed")?;
    let kept: Vec<String> = fx.files(&tip)?.into_keys().collect();
    assert_eq!(kept, ["file 0", "file 2"]);
    Ok(())
}

#[test]
fn a_branch_that_moves_meanwhile_is_tried_again_but_not_forever() -> TestResult {
    let fx = Fixture::new()?;
    let moved = |times: usize| -> (Arc<AtomicUsize>, Attachment) {
        let tried = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&tried);
        let attachment: Attachment = Arc::new(move |_, _| {
            if count.fetch_add(1, Ordering::SeqCst) < times {
                return Err(MergeError::Storage(StorageError::CasMismatch {
                    ref_name: MAIN.to_string(),
                    expected: None,
                    actual: None,
                }));
            }
            Ok(())
        });
        (tried, attachment)
    };
    let (tried, twice) = moved(2);
    for outcome in land_at_once(&fx, vec![Some(twice)])? {
        landed(outcome?)?;
    }
    assert_eq!(tried.load(Ordering::SeqCst), 3);
    let (tried, always) = moved(usize::MAX);
    let outcomes = land_at_once(&fx, vec![Some(always)])?;
    assert!(matches!(outcomes[..], [Err(MergeError::Coordination(_))]), "{outcomes:?}");
    assert!((3..100).contains(&tried.load(Ordering::SeqCst)));
    Ok(())
}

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
fn both_additions_land_only_in_code_and_only_where_the_repository_says_so() -> TestResult {
    let function = |name: &str| format!("fn {name}() {{\n    {name}2();\n}}\n");
    for (path, combine, lands) in
        [("lib.rs", true, true), ("lib.rs", false, false), ("notes.txt", true, false)]
    {
        let fx = Fixture::new()?;
        let policy = LandingPolicy {
            allow_additive_block_automerge: combine,
            ..LandingPolicy::default()
        };
        let base = fx.land_edits(&[], &[Edit::Write(path, "mod a;\n")])?;
        let grown = |name: &str| {
            fx.changeset(&[base], &[Edit::Write(path, &format!("mod a;\n{}", function(name)))])
        };
        let (one, two) = (grown("one")?, grown("two")?);
        landed(fx.coordinator.land_with_policy(single(MAIN, one, "alice"), &policy)?)?;
        let outcome = fx.coordinator.land_with_policy(single(MAIN, two, "bob"), &policy)?;
        let tip = fx.engine.catalog().get_ref(REPO, MAIN)?.ok_or("nothing landed")?;
        let mut wanted = format!("mod a;\n{}", function("one"));
        if lands {
            landed(outcome)?;
            wanted.push_str(&function("two"));
        } else {
            assert!(matches!(outcome, LandOutcome::Conflicted { .. }), "{path} {combine}");
        }
        assert_eq!(fx.files(&tip)?[path], wanted);
    }
    Ok(())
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
