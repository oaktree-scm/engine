use crate::support::{Edit, Fixture};
use oaktree_core::{FileMode, FileMutation, RepoPath};
use oaktree_crypto::{HashDomain, ObjectId, hash_domain};
use oaktree_derive::{DeriveError, FileEntry, TreeManifestEngine, TreeStager};
use oaktree_merge::{TextMergeOptions, TextMergeResult, merge_text_three_way_opts};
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
    fn ancestry_and_merge_bases_match_reachability(history in arb_history(), fresh in any::<bool>()) {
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
