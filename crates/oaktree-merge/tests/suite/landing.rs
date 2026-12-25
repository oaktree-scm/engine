use crate::support::{Edit, Fixture, MAIN, REPO, TestResult, files, landed, single};
use oaktree_core::RepoPath;
use oaktree_merge::{
    LandCandidate, LandOutcome, LandReceipt, LandRequest, LandingPolicy, MergeError, PathConflict,
};
use std::sync::Arc;

#[test]
fn a_very_old_base_still_sees_every_later_change() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(
        &[],
        &[Edit::Write("shared", "one\n"), Edit::Write("busy", "0\n")],
    )?;
    let landed_tip = fx.land_edits(&[base], &[Edit::Write("shared", "two\n")])?;
    let mut tip = landed_tip;
    for n in 0..4200 {
        let text = format!("{n}\n");
        tip = fx.commit(&[tip], &[Edit::Write("busy", &text)])?;
    }
    fx.move_main(landed_tip, tip)?;
    let stale = fx.changeset(&[base], &[Edit::Write("shared", "stale\n")])?;
    assert!(matches!(fx.land(stale)?, LandOutcome::Conflicted { .. }));
    assert_eq!(fx.files(&tip)?["shared"], "two\n");
    let unrelated = fx.land_edits(&[base], &[Edit::Write("new", "fine\n")])?;
    let result = fx.files(&unrelated)?;
    assert_eq!(result["shared"], "two\n");
    assert_eq!(result["busy"], "4199\n");
    assert_eq!(result["new"], "fine\n");
    Ok(())
}

#[test]
fn replacing_a_directory_with_a_file_keeps_the_file() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(
        &[],
        &[Edit::Write("foo/a", "a\n"), Edit::Write("foo/b", "b\n")],
    )?;
    let as_file = fx.land_edits(
        &[base],
        &[
            Edit::Remove("foo/a"),
            Edit::Remove("foo/b"),
            Edit::Write("foo", "file\n"),
        ],
    )?;
    assert_eq!(fx.files(&as_file)?, files(&[("foo", "file\n")]));
    let back = fx.land_edits(
        &[as_file],
        &[Edit::Remove("foo"), Edit::Write("foo/c", "c\n")],
    )?;
    assert_eq!(fx.files(&back)?, files(&[("foo/c", "c\n")]));
    Ok(())
}

#[test]
fn a_file_cannot_silently_replace_a_directory_or_the_reverse() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(
        &[],
        &[Edit::Write("readme", "r\n"), Edit::Write("bin", "x\n")],
    )?;
    let tip = fx.land_edits(&[base], &[Edit::Write("foo/x", "x\n")])?;
    let over_directory = fx.land(fx.changeset(&[base], &[Edit::Write("foo", "file\n")])?)?;
    let under_file = fx.land(fx.changeset(&[base], &[Edit::Write("bin/tool", "t\n")])?)?;
    for (outcome, path) in [(over_directory, "foo"), (under_file, "bin")] {
        let LandOutcome::Conflicted { conflicts, .. } = outcome else {
            return Err("collision was accepted".into());
        };
        assert_eq!(
            conflicts,
            vec![PathConflict::FileDirectoryCollision {
                path: RepoPath::new(path)?
            }]
        );
    }
    assert_eq!(fx.engine.catalog().get_ref(REPO, MAIN)?, Some(tip));
    Ok(())
}

#[test]
fn a_stack_lands_whole_or_not_at_all() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("a", "a\n"), Edit::Write("b", "b\n")])?;
    let first = fx.changeset(&[base], &[Edit::Write("a", "a1\n")])?;
    fx.engine.cas().put_changeset(&first)?;
    let second = fx.changeset(&[first.changeset_id()], &[Edit::Write("a", "a2\n")])?;
    fx.engine.cas().put_changeset(&second)?;
    let third = fx.changeset(&[second.changeset_id()], &[Edit::Write("b", "b1\n")])?;
    let submitted: Vec<_> = [&first, &second, &third].map(|c| c.changeset_id()).to_vec();
    let request = |stack: Vec<_>| LandRequest {
        starts_at: None,
        repo_ns: REPO.to_string(),
        target_ref: MAIN.to_string(),
        stack: stack
            .into_iter()
            .map(|changeset| LandCandidate {
                changeset,
                author_public_key: None,
                is_vouched: false,
            })
            .collect(),
        principal: "alice".to_string(),
        landed_at_ns: 0,
        dry_run: false,
        attachment: None,
    };

    let only_tip = fx.coordinator.land(request(vec![third.clone()]))?;
    assert!(matches!(only_tip, LandOutcome::Conflicted { .. }));
    let gap = fx
        .coordinator
        .land(request(vec![first.clone(), third.clone()]));
    assert!(matches!(gap, Err(MergeError::InvalidStack(_))));

    let moved = fx.land_edits(&[base], &[Edit::Write("b", "theirs\n")])?;
    let blocked = fx
        .coordinator
        .land(request(vec![first.clone(), second.clone(), third]))?;
    assert!(matches!(blocked, LandOutcome::Conflicted { .. }));
    assert_eq!(fx.engine.catalog().get_ref(REPO, MAIN)?, Some(moved));

    let receipt = landed(fx.coordinator.land(request(vec![first, second]))?)?;
    receipt.verify(&fx.keys.public_key())?;
    let forgeries: [fn(&mut LandReceipt); 6] = [
        |r| r.repo_ns.push('x'),
        |r| r.target_ref.push('x'),
        |r| r.landed_changeset_id = r.tree_manifest_id,
        |r| r.tree_manifest_id = r.landed_changeset_id,
        |r| r.oplog_seq += 1,
        |r| r.landed_stack.truncate(1),
    ];
    for forge in forgeries {
        let mut forged = receipt.clone();
        forge(&mut forged);
        assert!(forged.verify(&fx.keys.public_key()).is_err());
    }
    assert_eq!(
        receipt
            .landed_stack
            .iter()
            .map(|l| l.submitted_id)
            .collect::<Vec<_>>(),
        submitted[..2]
    );
    assert_eq!(
        fx.files(&receipt.landed_changeset_id)?,
        files(&[("a", "a2\n"), ("b", "theirs\n")])
    );
    for item in &receipt.landed_stack {
        assert!(fx.engine.cas().contains(&item.submitted_id));
        assert!(fx.engine.cas().contains(&item.landed_id));
    }
    Ok(())
}

#[test]
fn a_dry_run_predicts_the_landing_and_changes_nothing() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("a", "1\n")])?;
    let tip = fx.land_edits(&[base], &[Edit::Write("a", "2\n")])?;
    let mut request = single(
        MAIN,
        fx.changeset(&[base], &[Edit::Write("b", "b\n")])?,
        "alice",
    );
    request.dry_run = true;
    assert!(matches!(
        fx.coordinator.land(request)?,
        LandOutcome::DryRunReady {
            would_auto_rebase: true,
            touched_paths: 1,
            ..
        }
    ));
    assert_eq!(fx.engine.catalog().get_ref(REPO, MAIN)?, Some(tip));
    Ok(())
}

#[test]
fn each_landing_obeys_its_own_policy_and_a_bad_one_fails_alone() -> TestResult {
    let fx = Fixture::new()?;
    let base = fx.land_edits(&[], &[Edit::Write("a", "1\n")])?;
    fx.land_edits(&[base], &[Edit::Write("a", "2\n")])?;
    let mut workers = Vec::new();
    for n in 0..48usize {
        let coordinator = Arc::clone(&fx.coordinator);
        let path = format!("dir/{n}");
        let mut candidate = fx.changeset(&[base], &[Edit::Write(&path, "x\n")])?;
        if n % 3 == 1 {
            for mutation in candidate.mutations.values_mut() {
                if let oaktree_core::FileMutation::Upsert { size, .. } = mutation {
                    *size = 99;
                }
            }
        }
        workers.push(std::thread::spawn(move || {
            let policy = LandingPolicy {
                allow_path_automerge: n % 3 != 2,
                group_commit_window_us: 2_000,
                ..LandingPolicy::default()
            };
            let request = single(MAIN, candidate, "alice");
            (n % 3, coordinator.land_with_policy(request, &policy))
        }));
    }
    for worker in workers {
        let (kind, outcome) = worker.join().map_err(|_| "landing thread panicked")?;
        match kind {
            0 => assert!(matches!(outcome, Ok(LandOutcome::Landed(_)))),
            1 => assert!(matches!(outcome, Err(MergeError::InvalidStack(_)))),
            _ => assert!(matches!(outcome, Ok(LandOutcome::Conflicted { .. }))),
        }
    }
    let tip = fx
        .engine
        .catalog()
        .get_ref(REPO, MAIN)?
        .ok_or("branch vanished")?;
    assert_eq!(fx.files(&tip)?.len(), 17);
    assert_eq!(fx.coordinator.active_branch_queues(), 0);
    Ok(())
}

#[test]
fn a_change_reverted_on_main_does_not_come_back_from_a_feature_branch() -> TestResult {
    let fx = Fixture::new()?;
    let root = fx.commit(&[], &[Edit::Write("a", "good\n"), Edit::Write("f", "0\n")])?;
    let bad = fx.commit(&[root], &[Edit::Write("a", "bad\n")])?;
    let feature = fx.commit(&[root], &[Edit::Write("f", "1\n")])?;
    let feature_merged_main = fx.commit(&[feature, bad], &[Edit::Write("a", "bad\n")])?;
    let feature_tip = fx.commit(&[feature_merged_main], &[Edit::Write("f", "2\n")])?;
    let mut main = fx.commit(&[bad], &[Edit::Write("a", "good\n")])?;
    for n in 0..5 {
        let text = format!("{n}\n");
        main = fx.commit(&[main], &[Edit::Write("other", &text)])?;
    }
    let outcome = oaktree_merge::ThreeWayMerger::merge_changesets(&fx.engine, &main, &feature_tip)?;
    let oaktree_merge::MergeOutcome::Clean {
        lca,
        mutations_from_ours,
    } = outcome
    else {
        return Err("merge should be clean".into());
    };
    assert_eq!(lca, Some(bad));
    assert_eq!(
        mutations_from_ours
            .keys()
            .map(RepoPath::as_str)
            .collect::<Vec<_>>(),
        ["f"]
    );
    Ok(())
}

#[test]
fn many_stacked_merges_are_walked_once_each() -> TestResult {
    let fixture = Fixture::new()?;
    let mut tip = fixture.commit(&[], &[Edit::Write("a", "0\n")])?;
    let first = tip;
    for number in 0..120 {
        let left = fixture.commit(&[tip], &[Edit::Write("l", &format!("{number}\n"))])?;
        let right = fixture.commit(&[tip], &[Edit::Write("r", &format!("{number}\n"))])?;
        tip = fixture.commit(&[left, right], &[Edit::Write("r", &format!("{number}\n"))])?;
    }
    let started = std::time::Instant::now();
    assert!(fixture.engine.is_ancestor(&first, &tip)?);
    assert_eq!(fixture.engine.merge_bases(&first, &tip)?, vec![first]);
    let path = RepoPath::new("a")?;
    assert_eq!(fixture.engine.last_touched(&tip, &path)?, Some(first));
    assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
    Ok(())
}

#[test]
fn a_name_as_long_as_a_disk_allows_lands_and_is_read_back() -> TestResult {
    let fixture = Fixture::new()?;
    let name = format!("deep/{}", "n".repeat(255));
    let landed = fixture.land_edits(&[], &[Edit::Write(&name, "text\n")])?;
    assert_eq!(fixture.files(&landed)?, files(&[(&name, "text\n")]));
    Ok(())
}
