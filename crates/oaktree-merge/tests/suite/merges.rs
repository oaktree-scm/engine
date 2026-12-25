use crate::support::{Edit, Fixture, MAIN, REPO, TestResult, files, landed};
use oaktree_core::{Changeset, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_merge::{
    LandCandidate, LandOutcome, LandReceipt, LandRequest, LandingPolicy, MergeError, PathConflict,
    base_of, touched_paths,
};

fn land_all(fx: &Fixture, ids: &[ObjectId], policy: &LandingPolicy) -> TestResult<LandOutcome> {
    let stack: Vec<LandCandidate> = ids
        .iter()
        .map(|id| {
            Ok(LandCandidate {
                changeset: fx.engine.cas().get_changeset(id)?,
                author_public_key: None,
                is_vouched: false,
            })
        })
        .collect::<TestResult<_>>()?;
    let request = LandRequest {
        repo_ns: REPO.to_string(),
        target_ref: MAIN.to_string(),
        starts_at: None,
        stack,
        principal: "alice".to_string(),
        landed_at_ns: 1,
        dry_run: false,
        attachment: None,
    };
    Ok(fx.coordinator.land_with_policy(request, policy)?)
}

fn land(fx: &Fixture, ids: &[ObjectId]) -> TestResult<LandOutcome> {
    land_all(fx, ids, &LandingPolicy::default())
}

fn why_not(outcome: LandOutcome) -> TestResult<String> {
    match outcome {
        LandOutcome::Conflicted {
            fence_violation: Some(reason),
            ..
        } => Ok(reason),
        other => Err(format!("expected a reason, got {other:?}").into()),
    }
}

fn first_line(fx: &Fixture, from: ObjectId) -> TestResult<Vec<ObjectId>> {
    let mut line = Vec::new();
    let mut next = Some(from);
    while let Some(id) = next {
        line.push(id);
        next = fx.engine.position(&id)?.parents.first().copied();
    }
    Ok(line)
}

struct TwoLines {
    base: ObjectId,
    left: ObjectId,
    right: ObjectId,
    merge: ObjectId,
}

fn two_lines(fx: &Fixture) -> TestResult<TwoLines> {
    let base = fx.land_edits(&[], &[Edit::Write("a", "0\n"), Edit::Write("b", "0\n")])?;
    let left = fx.commit(&[base], &[Edit::Write("a", "left\n")])?;
    let right = fx.commit(&[base], &[Edit::Write("b", "right\n")])?;
    let merge = fx.commit(&[left, right], &[Edit::Write("b", "right\n")])?;
    Ok(TwoLines {
        base,
        left,
        right,
        merge,
    })
}

fn changes(fx: &Fixture, ids: &[ObjectId]) -> TestResult<Vec<Changeset>> {
    ids.iter().map(|id| Ok(fx.engine.cas().get_changeset(id)?)).collect()
}

fn landed_as(receipt: &LandReceipt) -> Vec<ObjectId> {
    receipt.landed_stack.iter().map(|item| item.landed_id).collect()
}

#[test]
fn a_merge_lands_with_everything_it_joins() -> TestResult {
    let fx = Fixture::new()?;
    let TwoLines { base, left, right, merge } = two_lines(&fx)?;
    let stack = [left, right, merge];
    assert_eq!(base_of(&fx.engine, &stack)?, Some(base));
    let receipt = landed(land(&fx, &stack)?)?;
    assert_eq!(landed_as(&receipt), stack);
    assert_eq!(receipt.landed_changeset_id, merge);
    assert!(!receipt.auto_rebased);
    assert_eq!(fx.files(&merge)?, files(&[("a", "left\n"), ("b", "right\n")]));
    assert_eq!(fx.engine.catalog().get_ref(REPO, MAIN)?, Some(merge));
    let path = RepoPath::new("b")?;
    assert_eq!(fx.engine.log_for_path(&merge, &path, 10, &|_| false)?, [right, base]);
    let blame = fx.engine.derive_blame(&merge, &path)?;
    assert_eq!(blame.spans[0].origin_changeset, right);
    Ok(())
}

#[test]
fn a_choice_made_differently_in_two_merges_is_shown_as_the_clash_it_is() -> TestResult {
    let fx = Fixture::new()?;
    let write = |text: &'static str| [Edit::Write("gone", text), Edit::Write("text", text)];
    let base = fx.land_edits(&[], &write("start\n"))?;
    let left = fx.commit(&[base], &write("left\n"))?;
    let right = fx.commit(&[base], &write("right\n"))?;
    let one = fx.commit(&[left, right], &[Edit::Remove("gone"), Edit::Write("text", "one\n")])?;
    let two = fx.commit(&[right, left], &write("two\n"))?;
    landed(land(&fx, &[left, right, one])?)?;
    let LandOutcome::Conflicted { conflicts, .. } = land(&fx, &[two])? else {
        return Err("a choice was undone".into());
    };
    let [
        PathConflict::ModifyDelete { path: gone, modified_in_ours: false },
        PathConflict::ContentConflict { path: text, hunks },
    ] = &conflicts[..]
    else {
        return Err(format!("{conflicts:?}").into());
    };
    assert_eq!((gone.as_str(), text.as_str(), hunks.len()), ("gone", "text", 1));
    assert_eq!(fx.engine.catalog().get_ref(REPO, MAIN)?, Some(one));
    Ok(())
}

#[test]
fn a_merge_still_lands_when_the_branch_moved() -> TestResult {
    let fx = Fixture::new()?;
    let TwoLines { base, left, right, merge } = two_lines(&fx)?;
    let stack = [left, right, merge];
    let other = fx.land_edits(&[base], &[Edit::Write("c", "other\n")])?;

    let strict = LandingPolicy {
        allow_path_automerge: false,
        ..LandingPolicy::default()
    };
    assert!(why_not(land_all(&fx, &stack, &strict)?)?.contains("moved"));
    let fenced = LandingPolicy {
        fenced_prefixes: vec![RepoPath::new("a")?],
        ..LandingPolicy::default()
    };
    let receipt = landed(land_all(&fx, &stack, &fenced)?)?;
    assert!(receipt.auto_rebased);
    let tip = receipt.landed_changeset_id;
    assert_eq!(landed_as(&receipt), [left, right, merge, tip]);
    let wanted = files(&[("a", "left\n"), ("b", "right\n"), ("c", "other\n")]);
    assert_eq!(fx.files(&tip)?, wanted);
    assert_eq!(first_line(&fx, tip)?, [tip, other, base]);
    for id in [left, right, merge, other] {
        assert!(fx.engine.is_ancestor(&id, &tip)?);
    }
    Ok(())
}

#[test]
fn a_merge_that_clashes_with_the_branch_is_a_conflict() -> TestResult {
    let fx = Fixture::new()?;
    let TwoLines { base, left, right, merge } = two_lines(&fx)?;
    let tip = fx.land_edits(&[base], &[Edit::Write("b", "other\n")])?;
    let LandOutcome::Conflicted { conflicts, .. } = land(&fx, &[left, right, merge])? else {
        return Err("two different edits of a line landed".into());
    };
    assert_eq!(conflicts.iter().map(|c| c.path().as_str()).collect::<Vec<_>>(), ["b"]);
    assert_eq!(fx.engine.catalog().get_ref(REPO, MAIN)?, Some(tip));

    let settled = fx.commit(&[tip, merge], &[Edit::Write("a", "left\n"), Edit::Write("b", "both\n")])?;
    let receipt = landed(land(&fx, &[left, right, merge, settled])?)?;
    assert_eq!(receipt.landed_changeset_id, settled);
    assert_eq!(fx.files(&settled)?, files(&[("a", "left\n"), ("b", "both\n")]));
    Ok(())
}

#[test]
fn a_branch_keeps_its_own_line_when_it_was_merged_the_other_way_round() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("a", "0\n")])?;
    let mine = fx.commit(&[base], &[Edit::Write("m", "mine\n")])?;
    let tip = fx.land_edits(&[base], &[Edit::Write("t", "theirs\n")])?;
    let merge = fx.commit(&[mine, tip], &[Edit::Write("t", "theirs\n")])?;
    let receipt = landed(land(&fx, &[mine, merge])?)?;
    let now = receipt.landed_changeset_id;
    assert_eq!(first_line(&fx, now)?, [now, tip, base]);
    let wanted = files(&[("a", "0\n"), ("m", "mine\n"), ("t", "theirs\n")]);
    assert_eq!(fx.files(&now)?, wanted);
    Ok(())
}

#[test]
fn a_merge_cannot_quietly_undo_what_the_branch_has() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("a", "0\n"), Edit::Write("b", "0\n")])?;
    let mine = fx.commit(&[base], &[Edit::Write("a", "mine\n")])?;
    let tip = fx.land_edits(&[base], &[Edit::Write("b", "theirs\n")])?;
    for parents in [[mine, tip], [tip, mine]] {
        let edits: &[Edit<'_>] = if parents[0] == mine {
            &[]
        } else {
            &[Edit::Write("a", "mine\n"), Edit::Write("b", "0\n")]
        };
        let lossy = fx.commit(&parents, edits)?;
        let reason = why_not(land(&fx, &[mine, lossy])?)?;
        assert!(reason.contains("undoes") && reason.contains("'b'"), "{reason}");
    }
    assert_eq!(fx.engine.catalog().get_ref(REPO, MAIN)?, Some(tip));
    Ok(())
}

#[test]
fn only_what_nobody_else_wrote_counts_as_touched_by_a_merge() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("a", "0\n"), Edit::Write("b", "0\n")])?;
    let mine = fx.commit(&[base], &[Edit::Write("a", "mine\n")])?;
    let tip = fx.land_edits(&[base], &[Edit::Write("a", "tip\n"), Edit::Write("b", "tip\n")])?;
    let edits = [Edit::Write("a", "both\n"), Edit::Write("b", "tip\n"), Edit::Write("c", "new\n")];
    let merge = fx.commit(&[mine, tip], &edits)?;
    let touched = |ids: &[ObjectId]| -> TestResult<Vec<String>> {
        let paths = touched_paths(&fx.engine, &changes(&fx, ids)?)?;
        Ok(paths.iter().map(ToString::to_string).collect())
    };
    assert_eq!(touched(&[merge])?, ["a", "c"]);
    assert_eq!(touched(&[mine, merge])?, ["a", "c"]);
    Ok(())
}

#[test]
fn a_stack_must_be_in_order_and_whole() -> TestResult {
    let fx = Fixture::new()?;
    let TwoLines { left, right, merge, .. } = two_lines(&fx)?;
    let refused = |ids: &[ObjectId]| -> TestResult<String> {
        match land(&fx, ids) {
            Ok(outcome) => why_not(outcome),
            Err(error) => match error.downcast_ref::<MergeError>() {
                Some(MergeError::InvalidStack(reason)) => Ok(reason.clone()),
                _ => Err(error),
            },
        }
    };
    assert!(refused(&[left, merge])?.contains("not on the target branch"));
    assert!(refused(&[merge, left, right])?.contains("must come after"));
    assert!(refused(&[left, right])?.contains("nothing later"));
    assert!(refused(&[left, left])?.contains("twice"));
    Ok(())
}
