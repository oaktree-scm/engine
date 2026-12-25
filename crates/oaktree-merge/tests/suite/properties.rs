use crate::support::{Edit, Fixture, TestResult};
use oaktree_core::{FileMode, FileMutation, RepoPath};
use oaktree_crypto::{HashDomain, ObjectId, hash_domain};
use oaktree_derive::{DeriveError, FileEntry, TreeManifestEngine, TreeStager};
use oaktree_merge::{
    BisectStep, MergeOutcome, PathConflict, TextMergeOptions, TextMergeResult, ThreeWayMerger,
    bisect_step, merge_text_three_way_opts,
};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

fn merged(base: &[u8], ours: &[u8], theirs: &[u8]) -> TextMergeResult {
    merge_text_three_way_opts(base, ours, theirs, TextMergeOptions::default())
}

type FlatTree = BTreeMap<String, ObjectId>;

fn name() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["a", "b", "c"]).prop_map(str::to_owned)
}

fn path() -> impl Strategy<Value = String> {
    prop::collection::vec(name(), 1..4).prop_map(|parts| parts.join("/"))
}

fn edits() -> impl Strategy<Value = BTreeMap<String, Option<u8>>> {
    prop::collection::btree_map(path(), prop::option::of(any::<u8>()), 1..6)
}

fn content(value: u8) -> ObjectId {
    hash_domain(HashDomain::Blob, &[value])
}

fn under(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|rest| rest.starts_with('/'))
}

#[test]
fn the_order_of_the_sides_does_not_change_a_merge() {
    let base = b"one\r\ntwo\r\n";
    let windows = b"one\r\ntwo\r\nthree";
    for other in [&b"zero\r\x83\none\r\nt"[..], b"zero\none\r\ntwo\r\n", b"zero\r\none\r\ntwo\r\n"] {
        assert_eq!(merged(base, windows, other), merged(base, other, windows));
    }
}

type State = Option<(usize, FileMode)>;

fn is_kept(base: State, side: State, merged: State) -> bool {
    match (side, merged) {
        (None, merged) => merged.is_none(),
        (Some(_), None) => false,
        (Some((text, mode)), Some((merged_text, merged_mode))) => {
            let (was_text, was_mode) = (base.map(|b| b.0), base.map(|b| b.1));
            let is_a_link = [mode, merged_mode].contains(&FileMode::Symlink);
            (was_text == Some(text) || text == merged_text)
                && (was_mode == Some(mode) || mode == merged_mode)
                && (!is_a_link || (text, mode) == (merged_text, merged_mode) || base == side)
        }
    }
}

#[test]
fn a_merge_keeps_both_changes_whole_or_asks_for_every_mix_of_file_states() -> TestResult {
    let fx = Fixture::new()?;
    let mut stager = TreeStager::new(fx.engine.cas());
    let blobs: Vec<ObjectId> =
        ["a\n", "b\n", "c\n"].iter().map(|text| stager.stage_blob(text.as_bytes().to_vec())).collect();
    let mut states: Vec<State> = vec![None];
    for mode in [FileMode::Regular, FileMode::Executable, FileMode::Symlink] {
        states.extend((0..blobs.len()).map(|text| Some((text, mode))));
    }
    let mut mixes = Vec::new();
    for base in &states {
        for ours in &states {
            mixes.extend(states.iter().map(|theirs| [*base, *ours, *theirs]));
        }
    }
    let mut trees = Vec::new();
    for side in 0..3 {
        let mut files = BTreeMap::new();
        for (number, mix) in mixes.iter().enumerate() {
            if let Some((text, mode)) = mix[side] {
                let file = FileMutation::Upsert { blob_id: blobs[text], mode, size: 2 };
                files.insert(RepoPath::new(format!("f{number}"))?, file);
            }
        }
        trees.push(stager.apply(None, &files)?);
    }
    let outcome = ThreeWayMerger::merge_trees(&mut stager, Some(&trees[0]), &trees[1], &trees[2], None)?;
    let MergeOutcome::Conflicted { conflicts, clean_mutations_from_ours: clean, .. } = outcome else {
        return Err("every mix merged".into());
    };
    let asked: BTreeSet<&RepoPath> = conflicts.iter().map(PathConflict::path).collect();
    let mut merged = 0;
    for (number, [base, ours, theirs]) in mixes.into_iter().enumerate() {
        let path = RepoPath::new(format!("f{number}"))?;
        let told = format!("base {base:?}, ours {ours:?}, theirs {theirs:?}");
        if asked.contains(&path) {
            assert!(ours != theirs && base != ours && base != theirs, "asked for nothing: {told}");
            continue;
        }
        let result = match clean.get(&path) {
            None => ours,
            Some(FileMutation::Delete) => None,
            Some(FileMutation::Upsert { blob_id, mode, .. }) => {
                blobs.iter().position(|blob| blob == blob_id).map(|text| (text, *mode))
            }
            Some(other) => return Err(format!("{told}: became {other:?}").into()),
        };
        let is_whole = (base == ours || is_kept(base, ours, result))
            && (base == theirs || is_kept(base, theirs, result));
        assert!(is_whole, "{told}: became {result:?}");
        merged += 1;
    }
    assert!(merged > 300, "only {merged} merged");
    Ok(())
}

type Held = Option<&'static str>;
type Place = [Held; 2];

fn settle(base: Option<Held>, ours: Held, theirs: Held) -> Option<Held> {
    if ours == theirs || base == Some(theirs) {
        Some(ours)
    } else if base == Some(ours) {
        Some(theirs)
    } else {
        None
    }
}

fn settle_place(base: [Option<Held>; 2], ours: Place, theirs: Place) -> [Option<Held>; 2] {
    let both = [0, 1].map(|n| settle(base[n], ours[n], theirs[n]));
    match both {
        [Some(Some(_)), Some(Some(_))] => [None, None],
        fine => fine,
    }
}

#[test]
fn a_merge_after_two_earlier_merges_never_undoes_a_choice_for_every_mix() -> TestResult {
    let fx = Fixture::new()?;
    let states: [Place; 5] =
        [[None, None], [Some("1\n"), None], [Some("2\n"), None], [Some("3\n"), None], [None, Some("x\n")]];
    let mixes: Vec<[Place; 5]> = (0..states.len().pow(5))
        .map(|n| [0, 1, 2, 3, 4].map(|digit| states[n / states.len().pow(digit) % states.len()]))
        .collect();
    let commit = |parents: &[ObjectId], before: Option<usize>, now: usize| -> TestResult<ObjectId> {
        let mut names = Vec::new();
        for (number, mix) in mixes.iter().enumerate() {
            for (part, name) in [format!("f{number}"), format!("f{number}/x")].into_iter().enumerate() {
                let was = before.and_then(|before| mix[before][part]);
                if was != mix[now][part] {
                    names.push((name, mix[now][part]));
                }
            }
        }
        let edits: Vec<Edit<'_>> = names
            .iter()
            .map(|(name, text)| text.map_or(Edit::Remove(name), |text| Edit::Write(name, text)))
            .collect();
        fx.commit(parents, &edits)
    };
    let root = commit(&[], None, 0)?;
    let (left, right) = (commit(&[root], Some(0), 1)?, commit(&[root], Some(0), 2)?);
    let ours = commit(&[left, right], Some(1), 3)?;
    let theirs = commit(&[right, left], Some(2), 4)?;
    assert_eq!(fx.engine.merge_bases(&ours, &theirs)?.len(), 2);

    let MergeOutcome::Conflicted { conflicts, clean_mutations_from_ours: clean, .. } =
        ThreeWayMerger::merge_changesets(&fx.engine, &ours, &theirs)?
    else {
        return Err("every mix merged".into());
    };
    let asked: BTreeSet<String> = conflicts.iter().map(|c| c.path().to_string()).collect();
    let mut wrong = Vec::new();
    let mut merged = 0;
    for (number, mix) in mixes.iter().enumerate() {
        let shared = settle_place(mix[0].map(Some), mix[1], mix[2]);
        let wanted = settle_place(shared, mix[3], mix[4]);
        let names = [format!("f{number}"), format!("f{number}/x")];
        if names.iter().any(|name| asked.contains(name)) {
            if !wanted.contains(&None) && (mix[3] == mix[4] || !shared.contains(&None)) {
                wrong.push(format!("asked for nothing: {mix:?}"));
            }
            continue;
        }
        for (part, name) in names.iter().enumerate() {
            let got = match clean.get(&RepoPath::new(name)?) {
                None => mix[3][part].map(str::to_string),
                Some(FileMutation::Upsert { blob_id, .. }) => {
                    Some(String::from_utf8(fx.engine.cas().get_blob_bytes(blob_id)?)?)
                }
                Some(_) => None,
            };
            if wanted[part].map(|held| held.map(str::to_string)) != Some(got.clone()) {
                wrong.push(format!("{name} became {got:?}: {mix:?}"));
            }
        }
        merged += 1;
    }
    assert!(wrong.is_empty(), "{} wrong of {}, such as {:#?}", wrong.len(), mixes.len(), &wrong[..wrong.len().min(6)]);
    assert!(merged > 1_000, "only {merged} merged");
    Ok(())
}

#[test]
fn lines_that_were_merged_into_each_other_again_and_again_still_merge_quickly() -> TestResult {
    let fx = Fixture::new()?;
    for (width, rounds) in [(3, 40), (2, 3_000)] {
        let root = fx.commit(&[], &[Edit::Write("f", "0\n"), Edit::Write("gone", "g\n")])?;
        let mut line = (0..width)
            .map(|n| fx.commit(&[root], &[Edit::Write("f", &format!("{n} {width}\n"))]))
            .collect::<TestResult<Vec<_>>>()?;
        for round in 0..rounds {
            line = (0..width)
                .map(|n| {
                    let mut parents = line.clone();
                    parents.rotate_left(n);
                    fx.commit(&parents, &[Edit::Write(&format!("own{n}"), &format!("{round}\n"))])
                })
                .collect::<TestResult<Vec<_>>>()?;
        }
        let started = std::time::Instant::now();
        let outcome = ThreeWayMerger::merge_changesets(&fx.engine, &line[0], &line[1])?;
        assert!(matches!(outcome, MergeOutcome::Conflicted { .. }));
        assert!(started.elapsed().as_secs() < 20, "{width} lines took {:?}", started.elapsed());
    }
    Ok(())
}

fn apply_to_model(tree: &FlatTree, edits: &BTreeMap<String, Option<u8>>) -> Option<FlatTree> {
    let mut next = tree.clone();
    for (path, edit) in edits {
        if edit.is_none() {
            next.remove(path);
        }
    }
    for (path, edit) in edits {
        if let Some(value) = edit {
            next.insert(path.clone(), content(*value));
        }
    }
    let valid = next.keys().all(|p| !next.keys().any(|q| under(q, p)));
    valid.then_some(next)
}

fn arb_history() -> impl Strategy<Value = Vec<Vec<usize>>> {
    prop::collection::vec(
        prop::collection::vec(any::<prop::sample::Index>(), 0..4),
        2..40,
    )
    .prop_map(|rows| {
        rows.into_iter()
            .enumerate()
            .map(|(n, picks)| {
                let mut parents: Vec<usize> = Vec::new();
                for pick in picks.iter().filter(|_| n > 0) {
                    let parent = pick.index(n);
                    if !parents.contains(&parent) {
                        parents.push(parent);
                    }
                }
                parents
            })
            .collect()
    })
}

fn ancestors(history: &[Vec<usize>], from: usize) -> BTreeSet<usize> {
    let mut seen = BTreeSet::from([from]);
    let mut stack = vec![from];
    while let Some(current) = stack.pop() {
        for parent in &history[current] {
            if seen.insert(*parent) {
                stack.push(*parent);
            }
        }
    }
    seen
}

fn build(fx: &Fixture, history: &[Vec<usize>]) -> TestResult<Vec<ObjectId>> {
    let mut ids: Vec<ObjectId> = Vec::new();
    for (n, parents) in history.iter().enumerate() {
        let parents: Vec<ObjectId> = parents.iter().map(|p| ids[*p]).collect();
        ids.push(fx.commit(&parents, &[Edit::Write("f", &format!("{n}\n"))])?);
    }
    Ok(ids)
}

fn hunt(
    history: &[Vec<usize>],
    culprit: usize,
    skipped: &BTreeSet<usize>,
) -> TestResult<(BisectStep, usize)> {
    let fx = Fixture::new()?;
    let ids = build(&fx, history)?;
    let skipped_ids: Vec<ObjectId> = skipped.iter().filter_map(|n| ids.get(*n)).copied().collect();
    let mut bad = history.len() - 1;
    let mut good: Vec<usize> = Vec::new();
    for tested in 0..=history.len() {
        let known: Vec<ObjectId> = good.iter().map(|n| ids[*n]).collect();
        let step = bisect_step(&fx.engine, &known, &ids[bad], &skipped_ids)?;
        let cleared: BTreeSet<usize> = good.iter().flat_map(|n| ancestors(history, *n)).collect();
        let suspects = |n: usize| -> BTreeSet<usize> {
            ancestors(history, n).difference(&cleared).copied().collect()
        };
        let all = suspects(bad);
        let worth = |n: usize| {
            let count = suspects(n).len();
            count.min(all.len() - count)
        };
        let choices: BTreeSet<usize> =
            all.iter().copied().filter(|n| *n != bad && !skipped.contains(n)).collect();
        let BisectStep::Test { changeset, suspects: left } = step else {
            assert!(all.len() == 1 || choices.is_empty());
            if let BisectStep::OnlySkippedLeft(left) = &step {
                assert_eq!(left.iter().collect::<BTreeSet<_>>(), all.iter().map(|n| &ids[*n]).collect());
                assert!(left.contains(&ids[culprit]));
            } else {
                assert_eq!(step, BisectStep::Found(ids[culprit]));
            }
            return Ok((step, tested));
        };
        let next = ids.iter().position(|id| *id == changeset).ok_or("an unknown change was chosen")?;
        assert_eq!(left, all.len());
        assert!(choices.contains(&next));
        if all.len() <= 64 {
            assert_eq!(Some(worth(next)), choices.iter().map(|n| worth(*n)).max());
        }
        if ancestors(history, next).contains(&culprit) {
            bad = next;
        } else {
            good.push(next);
        }
    }
    Err("the search never ended".into())
}

#[test]
fn a_very_long_history_is_searched_in_few_steps() -> TestResult {
    let history: Vec<Vec<usize>> = (0..8_400usize).map(|n| n.checked_sub(1).into_iter().collect()).collect();
    for (culprit, skipped) in [(1, BTreeSet::new()), (8_000, (4_200..4_300).collect())] {
        let (found, tested) = hunt(&history, culprit, &skipped)?;
        assert!(matches!(found, BisectStep::Found(_)));
        assert!(tested <= 16, "{tested}");
    }
    Ok(())
}

fn lines(max: usize) -> impl Strategy<Value = Vec<String>> {

    prop::collection::vec("[a-d]{0,2}", 0..max)
}

fn join(lines: &[String], ending: &str, final_newline: bool) -> Vec<u8> {
    let mut text = lines.join(ending);
    if final_newline && !lines.is_empty() {
        text.push_str(ending);
    }
    text.into_bytes()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn trees_match_a_flat_model(steps in prop::collection::vec(edits(), 1..8)) {
        let fx = Fixture::new().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let mut stager = TreeStager::new(fx.engine.cas());
        let mut model = FlatTree::new();
        let mut tree = None;
        for step in steps {
            let mutations: BTreeMap<RepoPath, FileMutation> = step
                .iter()
                .map(|(p, edit)| {
                    let mutation = match edit {
                        Some(value) => FileMutation::Upsert {
                            blob_id: content(*value),
                            mode: FileMode::Regular,
                            size: 1,
                        },
                        None => FileMutation::Delete,
                    };
                    RepoPath::new(p).map(|p| (p, mutation))
                })
                .collect::<Result<_, _>>()
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            match (apply_to_model(&model, &step), stager.apply(tree, &mutations)) {
                (Some(expected), Ok(next)) => {
                    let actual: FlatTree = TreeManifestEngine::diff_staged(&stager, None, Some(&next))
                        .map_err(|e| TestCaseError::fail(e.to_string()))?
                        .into_iter()
                        .filter_map(|(p, change)| match change {
                            oaktree_derive::TreeDiffChange::Added(FileEntry { blob_id, .. }) => {
                                Some((p.to_string(), blob_id))
                            }
                            _ => None,
                        })
                        .collect();
                    prop_assert_eq!(&actual, &expected);
                    model = expected;
                    tree = Some(next);
                }
                (None, Err(DeriveError::PathCollision(_))) => {}
                (expected, actual) => {
                    return Err(TestCaseError::fail(format!("model {expected:?}, tree {actual:?}")));
                }
            }
        }
    }

    #[test]
    fn a_search_always_names_the_change_that_broke_things(
        history in arb_history(),
        culprit in any::<prop::sample::Index>(),
        skipped in prop::collection::btree_set(0usize..40, 0..6),
    ) {
        let reachable: Vec<usize> = ancestors(&history, history.len() - 1).into_iter().collect();
        let culprit = reachable[culprit.index(reachable.len())];
        let found = hunt(&history, culprit, &skipped);
        prop_assert!(found.is_ok(), "{:?}", found.err());
    }

    #[test]
    fn ancestry_and_merge_bases_match_reachability(
history in arb_history(), fresh in any::<bool>()) {
        let fx = Fixture::new().map_err(|e| TestCaseError::fail(e.to_string()))?;
        let fail = |e: Box<dyn std::error::Error + Send + Sync>| TestCaseError::fail(e.to_string());
        let mut ids: Vec<ObjectId> = Vec::new();
        for (n, parents) in history.iter().enumerate() {
            let parent_ids: Vec<ObjectId> = parents.iter().map(|p| ids[*p]).collect();
            let text = format!("{n}\n");
            ids.push(fx.commit(&parent_ids, &[Edit::Write("f", &text)]).map_err(fail)?);
            if !fresh {
                fx.engine.is_ancestor(&ids[0], &ids[n]).map_err(|e| fail(e.into()))?;
            }
        }
        let reach: Vec<BTreeSet<usize>> = (0..history.len()).map(|n| ancestors(&history, n)).collect();
        for left in 0..history.len() {
            for right in 0..history.len() {
                let found = fx.engine.is_ancestor(&ids[left], &ids[right]);
                prop_assert_eq!(found.map_err(|e| fail(e.into()))?, reach[right].contains(&left));
                let common: BTreeSet<usize> = reach[left].intersection(&reach[right]).copied().collect();
                let best: BTreeSet<ObjectId> = common
                    .iter()
                    .filter(|c| !common.iter().any(|d| d != *c && reach[*d].contains(c)))
                    .map(|c| ids[*c])
                    .collect();
                let found = fx.engine.merge_bases(&ids[left], &ids[right]);
                let found: BTreeSet<ObjectId> = found.map_err(|e| fail(e.into()))?.into_iter().collect();
                prop_assert_eq!(found, best);
            }
        }
    }

    #[test]
    fn merging_one_sided_changes_is_exact(
        base in lines(12), ours in lines(12), crlf in any::<bool>(), end in any::<bool>(), end2 in any::<bool>(),
    ) {
        let ending = if crlf { "\r\n" } else { "\n" };
        let base = join(&base, ending, end);
        let ours = join(&ours, ending, end2);
        prop_assert_eq!(merged(&base, &ours, &base), TextMergeResult::Clean(ours.clone()));
        prop_assert_eq!(merged(&base, &base, &ours), TextMergeResult::Clean(ours.clone()));
        prop_assert_eq!(merged(&base, &ours, &ours), TextMergeResult::Clean(ours));
    }

    #[test]
    fn separate_edits_combine_and_keep_line_endings(
        head in lines(6), tail in lines(6), ours_new in lines(4), theirs_new in lines(4),
        crlf in any::<bool>(), end in any::<bool>(),
    ) {
        let ending = if crlf { "\r\n" } else { "\n" };
        let anchor: Vec<String> = (0..4).map(|n| format!("anchor {n}")).collect();
        let build = |top: &[String], bottom: &[String]| {
            let all: Vec<String> = [top, &anchor, bottom].concat();
            join(&all, ending, end)
        };
        let merged = merged(
            &build(&head, &tail),
            &build(&ours_new, &tail),
            &build(&head, &theirs_new),
        );
        prop_assert_eq!(merged, TextMergeResult::Clean(build(&ours_new, &theirs_new)));
    }

    #[test]
    fn clean_merges_are_symmetric(base in lines(8), ours in lines(8), theirs in lines(8)) {
        let (base, ours, theirs) = (join(&base, "\n", true), join(&ours, "\n", true), join(&theirs, "\n", true));
        let forward = merged(&base, &ours, &theirs);
        let backward = merged(&base, &theirs, &ours);
        match (forward, backward) {
            (TextMergeResult::Clean(a), TextMergeResult::Clean(b)) => prop_assert_eq!(a, b),
            (TextMergeResult::Conflicted { .. }, TextMergeResult::Conflicted { .. }) => {}
            other => return Err(TestCaseError::fail(format!("{other:?}"))),
        }
    }
}
