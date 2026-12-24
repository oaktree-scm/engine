use oaktree_core::{Changeset, FileMode, FileMutation, RepoPath};
use oaktree_crypto::ObjectId;
use oaktree_derive::{DerivationEngine, TreeManifestEngine, View};
use oaktree_storage::{DerivedSlot, MvccCatalog, SegmentCas, SegmentCasConfig};
use std::collections::BTreeMap;
use std::sync::Arc;

type Any<T> = Result<T, Box<dyn std::error::Error>>;

struct Yard {
    dir: tempfile::TempDir,
    engine: DerivationEngine,
    made: std::cell::Cell<i64>,
}

enum Edit<'a> {
    Write(&'a str),
    CopyOf(&'a str, &'a str),
    Delete,
}

use Edit::{CopyOf, Delete, Write};

impl Yard {
    fn new() -> Any<Self> {
        let dir = tempfile::tempdir()?;
        let engine = Self::open(&dir)?;
        Ok(Self {
            dir,
            engine,
            made: std::cell::Cell::new(0),
        })
    }

    fn open(dir: &tempfile::TempDir) -> Any<DerivationEngine> {
        let cas = SegmentCas::open(dir.path().join("cas"), SegmentCasConfig::default())?;
        let catalog = MvccCatalog::open(dir.path().join("catalog.redb"))?;
        Ok(DerivationEngine::new(Arc::new(cas), Arc::new(catalog)))
    }

    fn reopen(self) -> Any<Self> {
        let Self { dir, engine, made } = self;
        drop(engine);
        let engine = Self::open(&dir)?;
        Ok(Self { dir, engine, made })
    }

    fn change(&self, author: &str, parents: &[ObjectId], edits: &[(&str, Edit<'_>)]) -> Any<ObjectId> {
        let mut mutations = BTreeMap::new();
        for (path, edit) in edits {
            let file = |text: &str| -> Any<(ObjectId, u64)> {
                Ok((self.engine.cas().put_blob_bytes(text.as_bytes())?, text.len() as u64))
            };
            let mode = FileMode::Regular;
            let mutation = match edit {
                Write(text) => {
                    let (blob_id, size) = file(text)?;
                    FileMutation::Upsert { blob_id, mode, size }
                }
                CopyOf(source, text) => {
                    let (blob_id, size) = file(text)?;
                    let source = RepoPath::new(source)?;
                    FileMutation::Copy { source, blob_id, mode, size }
                }
                Delete => FileMutation::Delete,
            };
            mutations.insert(RepoPath::new(path)?, mutation);
        }
        self.made.set(self.made.get() + 1);
        Ok(self.engine.cas().put_changeset(&Changeset {
            depth: self.engine.depth_above(parents)?,
            parents: parents.iter().copied().collect(),
            author: author.to_string(),
            author_key_id: [0; 16],
            timestamp_ns: self.made.get(),
            message: format!("change {}", self.made.get()),
            metadata: BTreeMap::new(),
            mutations,
            signature: None,
        })?)
    }

    fn authors(&self, change: &ObjectId, path: &str) -> Any<Vec<String>> {
        let blame = self.engine.derive_blame(change, &RepoPath::new(path)?)?;
        Ok(blame
            .spans
            .into_iter()
            .flat_map(|span| vec![span.author; span.line_count])
            .collect())
    }
}

#[test]
fn blame_goes_through_every_parent_of_a_merge() -> Any<()> {
    let yard = Yard::new()?;
    let base = yard.change("ana", &[], &[("f", Write("1\n2\n3\n4\n5\n"))])?;
    let left = yard.change("ben", &[base], &[("f", Write("one\n2\n3\n4\n5\n"))])?;
    let right = yard.change("cleo", &[base], &[("f", Write("1\n2\n3\n4\nfive\n"))])?;
    let merged =
        yard.change("dan", &[left, right], &[("f", Write("one\n2\nthree\n4\nfive\n"))])?;
    assert_eq!(yard.authors(&merged, "f")?, ["ben", "ana", "dan", "ana", "cleo"]);
    Ok(())
}

#[test]
fn moved_and_copied_files_keep_their_history() -> Any<()> {
    let yard = Yard::new()?;
    let text: String = (0..20).map(|n| format!("line number {n}\n")).collect();
    let first = yard.change(
        "ana",
        &[],
        &[("old/a.txt", Write(&text)), ("old/b.txt", Write("nothing alike at all\n"))],
    )?;
    let edited = text.replace("number 7\n", "number seven\n");
    let moved = yard.change(
        "ben",
        &[first],
        &[("old/a.txt", Delete), ("new/a.txt", Write(&edited)), ("new/c.txt", Write("fresh\n"))],
    )?;
    let copies = yard.engine.copies_of(&moved)?;
    assert_eq!(copies.len(), 1);
    let copied = &copies[&RepoPath::new("new/a.txt")?];
    assert_eq!(copied.source.as_str(), "old/a.txt");
    assert!(copied.moved && (90..100).contains(&copied.percent_same), "{copied:?}");

    let said = yard.change(
        "cleo",
        &[moved],
        &[("far/away.txt", CopyOf("new/a.txt", &format!("top\n{edited}")))],
    )?;
    let copied = &yard.engine.copies_of(&said)?[&RepoPath::new("far/away.txt")?];
    assert!(copied.source.as_str() == "new/a.txt" && !copied.moved);

    let authors = yard.authors(&said, "far/away.txt")?;
    assert_eq!(authors.len(), 21);
    assert_eq!((authors[0].as_str(), authors[1].as_str(), authors[8].as_str()), ("cleo", "ana", "ben"));

    let path = RepoPath::new("far/away.txt")?;
    let log = |follow: &dyn Fn(&RepoPath) -> bool| yard.engine.log_for_path(&said, &path, 10, follow);
    assert_eq!(log(&|_| true)?, [said, moved, first]);
    assert_eq!(log(&|_| false)?, [said]);
    assert_eq!(log(&|source| source.as_str() != "old/a.txt")?, [said, moved]);
    Ok(())
}

struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }
}

const WORDS: [&str; 10] = [
    "server", "Client", "mod", "a", "index", "tests", "util", "rs", "Main", "derived",
];

#[test]
fn searches_find_exactly_what_reading_everything_finds() -> Any<()> {
    let mut yard = Yard::new()?;
    let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let mut tip: Option<ObjectId> = None;
    for round in 0..12 {
        let before = tip;
        let mut edits: BTreeMap<String, Option<String>> = BTreeMap::new();
        for _ in 0..25 {
            let depth = dice.roll(4);
            let mut path: String = (0..depth).map(|_| format!("{}/", WORDS[dice.roll(10)])).collect();
            path.push_str(&format!("{}_{}.txt", WORDS[dice.roll(10)], dice.roll(6)));
            let text: Vec<&str> = (0..dice.roll(12)).map(|_| WORDS[dice.roll(10)]).collect();
            edits.insert(path, (dice.roll(5) > 0).then(|| text.join([" ", "\n", ""][dice.roll(3)])));
        }
        edits.retain(|path, text| text.is_some() || files.contains_key(path));
        for (path, text) in &edits {
            match text {
                Some(text) => files.insert(path.clone(), text.clone()),
                None => files.remove(path),
            };
        }
        let said: Vec<(&str, Edit<'_>)> = edits
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_deref().map_or(Delete, Write)))
            .collect();
        let parents: Vec<ObjectId> = tip.into_iter().collect();
        let change = yard.change("ana", &parents, &said)?;
        tip = Some(change);
        if round % 2 == 0 {
            yard.engine.get_ready(before.as_ref(), &change)?;
        }
        if round == 6 {
            yard = yard.reopen()?;
        }
        for query in ["server", "tests/util", "od/a", "x_1", "MAIN", "ient_", "rs/", "derived_3.txt", "nowhere"] {
            let lowered = query.to_ascii_lowercase();
            let mut found: Vec<String> = yard
                .engine
                .find_paths(
                    &change,
                    &[query],
                    usize::MAX,
                    &|path| path.as_str().to_ascii_lowercase().contains(&lowered),
                    &|_| true,
                )?
                .into_iter()
                .map(|(path, _)| path.to_string())
                .collect();
            found.sort();
            let wanted: Vec<&String> =
                files.keys().filter(|path| path.to_ascii_lowercase().contains(&lowered)).collect();
            assert_eq!(found.iter().collect::<Vec<_>>(), wanted, "{query} in round {round}");
        }
        for query in ["server", "derivedmod", "client index", "ma", "NOWHERE"] {
            let lowered = query.to_ascii_lowercase();
            let mut found: Vec<String> = yard
                .engine
                .search_code(&change, query, &View::default(), usize::MAX, &|_| true)?
                .into_iter()
                .map(|hit| hit.path.to_string())
                .collect();
            found.sort();
            found.dedup();
            let holds = |text: &String| text.lines().any(|line| line.to_ascii_lowercase().contains(&lowered));
            let wanted: Vec<&String> =
                files.iter().filter(|(_, text)| holds(text)).map(|(path, _)| path).collect();
            assert_eq!(found.iter().collect::<Vec<_>>(), wanted, "{query} in round {round}");
        }
    }
    Ok(())
}

#[test]
fn indexes_are_kept_for_directories_that_did_not_change() -> Any<()> {
    let yard = Yard::new()?;
    let first = yard.change("ana", &[], &[("a/x.txt", Write("one")), ("b/y.txt", Write("two"))])?;
    yard.engine.get_ready(None, &first)?;
    let second = yard.change("ana", &[first], &[("a/x.txt", Write("three"))])?;
    let tree = yard.engine.derive_tree_manifest(&second)?;
    let below = TreeManifestEngine::directories(yard.engine.cas(), &tree, &View::default())?;
    let ready = |slot| -> Any<Vec<String>> {
        let mut ready = Vec::new();
        for (path, tree) in &below {
            if yard.engine.catalog().get_derived(slot, tree, "")?.is_some() {
                ready.push(path.as_ref().map(ToString::to_string).unwrap_or_default());
            }
        }
        ready.sort();
        Ok(ready)
    };
    assert_eq!(ready(DerivedSlot::ContentIndex)?, ["b"]);
    yard.engine.get_ready(Some(&first), &second)?;
    assert_eq!(ready(DerivedSlot::ContentIndex)?, ["", "a", "b"]);
    assert_eq!(ready(DerivedSlot::PathIndex)?, ["", "a", "b"]);
    Ok(())
}

#[test]
fn many_asking_at_once_all_get_an_answer_and_a_failure_is_not_remembered() -> Any<()> {
    let yard = Yard::new()?;
    let first = yard.change("ana", &[], &[("f", Write("1\n2\n"))])?;
    let late = "1\n2\nlate\n";
    let elsewhere = Yard::new()?;
    let missing = elsewhere.change("ana", &[], &[("f", Write(late))])?;
    let mut change = elsewhere.engine.cas().get_changeset(&missing)?;
    change.parents.push(first);
    change.depth = 1;
    let change = yard.engine.cas().put_changeset(&change)?;
    let path = RepoPath::new("f")?;
    let ask = || {
        std::thread::scope(|scope| {
            let all: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| yard.engine.derive_blame(&change, &path)))
                .collect();
            all.into_iter().map(|one| one.join().map(|r| r.is_ok()).unwrap_or(false)).collect::<Vec<_>>()
        })
    };
    assert!(ask().iter().all(|fine| !fine));
    yard.engine.cas().put_blob_bytes(late.as_bytes())?;
    assert!(ask().iter().all(|fine| *fine));
    Ok(())
}
