use crate::support::{Edit, Fixture, MAIN, REPO, TestResult, landed, single};
use oaktree_core::{Changeset, FileMode, FileMutation, RepoPath};
use oaktree_crypto::{HybridKeypair, ObjectId};
use oaktree_derive::TreeStager;
use oaktree_merge::{
    LandCandidate, LandOutcome, LandingPolicy, MAX_STACK_CHANGESETS, MergeError, PathConflict,
    REPLAYED_FROM_META_KEY, StackShape, TextMergeOptions, TextMergeResult, has_conflict_markers,
    merge_text_three_way_opts,
};

const START: &str = "one\ntwo\nthree\nfour\nfive\n";

fn reason(outcome: LandOutcome) -> TestResult<String> {
    match outcome {
        LandOutcome::Conflicted {
            fence_violation: Some(reason),
            conflicts,
            ..
        } if conflicts.is_empty() => Ok(reason),
        other => Err(format!("expected a refusal with a reason, got {other:?}").into()),
    }
}

#[test]
fn a_moved_change_keeps_both_edits_and_says_where_it_came_from() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("a", START)])?;
    let tip = fx.land_edits(&[base], &[Edit::Write("a", "ONE\ntwo\nthree\nfour\nfive\n")])?;
    let change = fx.changeset(&[base], &[Edit::Write("a", "one\ntwo\nthree\nfour\nFIVE\n")])?;

    let whole_files_only = LandingPolicy {
        allow_hunk_automerge: false,
        ..LandingPolicy::default()
    };
    let refused =
        fx.coordinator.land_with_policy(single(MAIN, change.clone(), "alice"), &whole_files_only)?;
    let LandOutcome::Conflicted { conflicts, .. } = refused else {
        return Err("one file was merged against the rules".into());
    };
    assert_eq!(conflicts.iter().map(PathConflict::path).collect::<Vec<_>>(), [&RepoPath::new("a")?]);

    let signed = LandingPolicy {
        require_pq_signature: true,
        ..LandingPolicy::default()
    };
    let author = HybridKeypair::generate()?;
    let mut change = change;
    change.sign(&author);
    let mut request = single(MAIN, change.clone(), "alice");
    request.stack[0].author_public_key = Some(author.public_key());
    let receipt = landed(fx.coordinator.land_with_policy(request, &signed)?)?;
    assert!(receipt.auto_rebased);
    assert_eq!(fx.files(&receipt.landed_changeset_id)?["a"], "ONE\ntwo\nthree\nfour\nFIVE\n");
    let made = fx.engine.cas().get_changeset(&receipt.landed_changeset_id)?;
    assert_eq!(made.parents.as_slice(), [tip]);
    assert_eq!(made.depth, fx.engine.cas().get_changeset(&tip)?.depth + 1);
    assert_eq!(made.metadata[REPLAYED_FROM_META_KEY], change.changeset_id().to_hex());
    made.verify_signature(&fx.keys.public_key())?;
    assert_eq!(fx.engine.cas().get_changeset(&change.changeset_id())?, change);
    Ok(())
}

#[test]
fn a_signature_is_checked_whenever_there_is_one_and_demanded_when_required() -> TestResult {
    let fx = Fixture::new()?;
    let (author, other) = (HybridKeypair::generate()?, HybridKeypair::generate()?);
    let unsigned = fx.changeset(&[], &[Edit::Write("a", "1\n")])?;
    let mut signed = unsigned.clone();
    signed.sign(&author);
    let mut forged = signed.clone();
    forged.message.push('!');
    let cases = [
        (&unsigned, None, false, false, true),
        (&unsigned, None, true, false, false),
        (&unsigned, Some(&author), false, false, true),
        (&unsigned, Some(&author), true, false, false),
        (&signed, Some(&author), true, false, true),
        (&signed, Some(&author), false, false, true),
        (&signed, Some(&other), true, false, false),
        (&signed, Some(&other), false, false, false),
        (&signed, None, true, false, false),
        (&forged, Some(&author), true, false, false),
        (&forged, Some(&author), false, false, false),
        (&unsigned, None, true, true, true),
    ];
    for (number, (change, key, require, vouched, fine)) in cases.into_iter().enumerate() {
        let policy = LandingPolicy {
            require_pq_signature: require,
            ..LandingPolicy::default()
        };
        let mut request = single(&format!("branches/case{number}"), change.clone(), "alice");
        request.stack[0].author_public_key = key.map(HybridKeypair::public_key);
        request.stack[0].is_vouched = vouched;
        let outcome = fx.coordinator.land_with_policy(request, &policy);
        assert_eq!(matches!(outcome, Ok(LandOutcome::Landed(_))), fine, "case {number}: {outcome:?}");
        assert!(fine || outcome.is_err(), "case {number}");
    }
    Ok(())
}

#[test]
fn a_fenced_folder_that_changed_must_be_seen_first() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("api/a", "a\n"), Edit::Write("web/w", "w\n")])?;
    let policy = LandingPolicy {
        fenced_prefixes: vec![RepoPath::new("api")?],
        ..LandingPolicy::default()
    };
    let land = |parent: ObjectId, path: &str| -> TestResult<LandOutcome> {
        let change = fx.changeset(&[parent], &[Edit::Write(path, "new\n")])?;
        Ok(fx.coordinator.land_with_policy(single(MAIN, change, "alice"), &policy)?)
    };
    landed(land(base, "web/w")?)?;
    let tip = landed(land(base, "api/b")?)?.landed_changeset_id;
    assert!(reason(land(base, "api/c")?)?.contains("api is fenced"));
    landed(land(base, "apiary")?)?;
    landed(land(tip, "api/c")?)?;
    Ok(())
}

#[test]
fn work_built_on_something_unknown_is_refused_with_the_reason() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("a", "a\n")])?;
    let elsewhere = fx.commit(&[base], &[Edit::Write("b", "b\n")])?;
    let mut change = fx.changeset(&[base], &[Edit::Write("c", "c\n")])?;
    for parent in [elsewhere, change.changeset_id()] {
        change.parents = [parent].into_iter().collect();
        let refusal = reason(fx.coordinator.land(single(MAIN, change.clone(), "alice"))?)?;
        assert!(refusal.contains("not on the target branch"), "{refusal}");
    }
    let still = LandingPolicy {
        allow_path_automerge: false,
        ..LandingPolicy::default()
    };
    change.parents = [base].into_iter().collect();
    fx.land_edits(&[base], &[Edit::Write("d", "d\n")])?;
    let refusal =
        reason(fx.coordinator.land_with_policy(single(MAIN, change, "alice"), &still)?)?;
    assert!(refusal.contains("forbids automatic rebase"), "{refusal}");
    Ok(())
}

#[test]
fn a_stack_has_a_first_change_and_a_limit() -> TestResult {
    let fx = Fixture::new()?;
    let mut line: Vec<Changeset> = vec![fx.changeset(&[], &[])?];
    while line.len() <= MAX_STACK_CHANGESETS {
        let mut next = line[line.len() - 1].clone();
        next.parents = [next.changeset_id()].into_iter().collect();
        line.push(next);
    }
    for (size, fine) in [(0, false), (1, true), (MAX_STACK_CHANGESETS, true), (line.len(), false)] {
        let shape = StackShape::of(line[..size].iter());
        assert_eq!(shape.is_ok(), fine, "{size}");
        assert!(fine || matches!(shape, Err(MergeError::InvalidStack(_))));
    }
    Ok(())
}

fn clash(base: &str, ours: &str, theirs: &str, theirs_is_mine: bool) -> TestResult<(String, usize)> {
    let options = TextMergeOptions {
        theirs_is_mine,
        ..TextMergeOptions::default()
    };
    match merge_text_three_way_opts(base.as_bytes(), ours.as_bytes(), theirs.as_bytes(), options) {
        TextMergeResult::Conflicted {
            rendered_with_markers,
            hunks,
        } => {
            assert!(has_conflict_markers(&rendered_with_markers));
            for hunk in &hunks {
                assert_eq!(hunk.base_lines, ["three"]);
                assert_eq!(hunk.ours_lines, ["3 ours"]);
                assert_eq!(hunk.theirs_lines, ["3 theirs", "more"]);
                assert_eq!(hunk.base_start_line, 3);
            }
            Ok((String::from_utf8(rendered_with_markers)?, hunks.len()))
        }
        TextMergeResult::Clean(_) => Err("two different edits of one line merged".into()),
    }
}

#[test]
fn a_clash_is_shown_whole_with_the_line_endings_of_the_file() -> TestResult {
    let ours = START.replace("three", "3 ours");
    let theirs = START.replace("three", "3 theirs\nmore");
    let shown = |above: &str, below: &str| {
        format!(
            "one\ntwo\n<<<<<<< {above}\n3 ours\n=======\n3 theirs\nmore\n>>>>>>> {below}\nfour\nfive\n"
        )
    };
    assert_eq!(clash(START, &ours, &theirs, false)?, (shown("mine", "theirs"), 1));
    assert_eq!(clash(START, &ours, &theirs, true)?, (shown("theirs", "mine"), 1));
    let windows = |text: &str| text.replace('\n', "\r\n");
    assert_eq!(
        clash(&windows(START), &windows(&ours), &windows(&theirs), false)?,
        (windows(&shown("mine", "theirs")), 1)
    );
    let cut = |text: &str| text.split("four").next().unwrap_or_default().trim_end().to_string();
    let (rendered, _) = clash(&cut(START), &cut(&ours), &cut(&theirs), false)?;
    assert_eq!(rendered, format!("{}\n", cut(&shown("mine", "theirs"))));
    Ok(())
}

#[test]
fn only_a_whole_set_of_markers_counts_as_unsettled() {
    let whole = ["<<<<<<< mine", "a", "=======", "b", ">>>>>>> theirs"];
    let holds = |lines: &[&str]| has_conflict_markers(lines.join("\n").as_bytes());
    assert!(holds(&whole));
    assert!(has_conflict_markers(whole.join("\r\n").as_bytes()));
    assert!(holds(&["<<<<<<< theirs", "=======", ">>>>>>> mine", "after"]));
    for gone in [0, 2, 4] {
        let mut lines = whole.to_vec();
        lines.remove(gone);
        assert!(!holds(&lines), "without line {gone}");
    }
    let mut backwards = whole;
    backwards.reverse();
    assert!(!holds(&backwards));
    assert!(!holds(&["Title", "=======", "text"]));
    assert!(!holds(&["<<<<<<< someone", "=======", ">>>>>>> else"]));
    assert!(!holds(&[]));
}

#[test]
fn nothing_lands_that_could_not_be_read_again() -> TestResult {
    let long = "t".repeat(1 << 20);
    let many = |n: usize| (0..n).map(|n| (format!("k{n}"), "v".to_string())).collect();
    for (what, message, metadata) in
        [("a long title", long, many(0)), ("many notes", "m".to_string(), many(1024))]
    {
        for is_merge in [false, true] {
            let fx = Fixture::new()?;
            let base = fx.land_edits(&[], &[Edit::Write("a", "a\n")])?;
            let mut stack = Vec::new();
            let mut parents = vec![base];
            if is_merge {
                for name in ["left", "right"] {
                    stack.push(fx.changeset(&[base], &[Edit::Write(name, "x\n")])?);
                }
                parents = stack.iter().map(Changeset::changeset_id).collect();
                for change in &stack {
                    fx.engine.cas().put_changeset(change)?;
                }
            }
            let brought = if is_merge { "right" } else { "c" };
            let mut change = fx.changeset(&parents, &[Edit::Write(brought, "x\n")])?;
            change.message.clone_from(&message);
            change.metadata.clone_from(&metadata);
            stack.push(change);
            fx.land_edits(&[base], &[Edit::Write("b", "b\n")])?;
            let mut request = single(MAIN, stack[0].clone(), "alice");
            request.stack = stack
                .into_iter()
                .map(|changeset| LandCandidate {
                    changeset,
                    author_public_key: None,
                    is_vouched: false,
                })
                .collect();
            let outcome = fx.coordinator.land(request);
            let tip = fx.engine.catalog().get_ref(REPO, MAIN)?.ok_or("the branch is gone")?;
            let read = fx.engine.cas().get_changeset(&tip);
            assert!(read.is_ok(), "{what}, merge {is_merge}: {:?} after {outcome:?}", read.err());
            assert!(fx.files(&tip)?.len() >= 2);
        }
    }
    Ok(())
}

#[test]
fn a_folder_with_too_many_names_is_refused_before_anything_is_kept() -> TestResult {
    let fx = Fixture::new()?;
    let mut stager = TreeStager::new(fx.engine.cas());
    let file = FileMutation::Upsert {
        blob_id: stager.stage_blob(b"x".to_vec()),
        mode: FileMode::Regular,
        size: 1,
    };
    let mut files = std::collections::BTreeMap::new();
    for number in 0..500_000 {
        files.insert(RepoPath::new(format!("d/{number}"))?, file.clone());
    }
    let tree = stager.apply(None, &files)?;
    fx.engine.cas().put_batch(&stager.take_pending())?;
    let path = RepoPath::new("d/499999")?;
    assert!(TreeStager::new(fx.engine.cas()).file_at(Some(&tree), &path)?.is_some());
    let one_more = [(RepoPath::new("d/more")?, file)].into_iter().collect();
    let told = stager.apply(Some(tree), &one_more).err().map(|e| e.to_string()).unwrap_or_default();
    assert!(told.contains("one folder may hold at most"), "{told}");
    Ok(())
}
