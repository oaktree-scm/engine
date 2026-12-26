use std::collections::{BTreeMap, HashMap};
use oaktree_core::{
    CanonicalReader, CanonicalWriter, Changeset, CoreError, FileMutation, MAX_SEGMENT_BYTES,
    ObjectKind, RepoPath,
};
use oaktree_crypto::{HashDomain, ObjectId, hash_domain};
use oaktree_storage::{DerivedSlot, SegmentCas};
use crate::derived::{Derived, Made, Plan, Stage, Wanted, When};
use crate::{DerivationEngine, DeriveError, TreeManifestEngine};

const NODE_VERSION: u8 = 2;
const MOST_NAMES: usize = 256;
const WAYS: usize = 16;
const DEEPEST: usize = 32;
const MAX_NODE_ENTRIES: usize = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HistoryEntry {
    last_touched: ObjectId,
    children: Option<ObjectId>,
}

#[derive(Debug, Clone)]
enum HistoryNode {
    Names(BTreeMap<String, HistoryEntry>),
    Split(Box<[Option<ObjectId>; WAYS]>),
}

fn way(name: &str, depth: usize) -> usize {
    let digest = hash_domain(HashDomain::Token, name.as_bytes());
    let byte = digest.as_bytes()[depth / 2];
    usize::from(if depth.is_multiple_of(2) { byte >> 4 } else { byte & 15 })
}

fn write_id(w: &mut CanonicalWriter, id: Option<&ObjectId>) {
    match id {
        Some(id) => {
            w.write_u8(1);
            w.write_fixed(id.as_bytes());
        }
        None => w.write_u8(0),
    }
}

fn read_id(r: &mut CanonicalReader<'_>) -> Result<Option<ObjectId>, DeriveError> {
    match r.read_u8()? {
        0 => Ok(None),
        1 => Ok(Some(ObjectId::from_bytes(r.read_fixed::<32>()?))),
        tag => Err(CoreError::Decode(format!("invalid path history tag: {tag}")).into()),
    }
}

impl HistoryNode {
    fn encode(&self) -> Vec<u8> {
        let mut w = CanonicalWriter::with_capacity(64);
        w.write_u8(NODE_VERSION);
        match self {
            Self::Names(entries) => {
                w.write_u8(0);
                w.write_u32(entries.len() as u32);
                for (name, entry) in entries {
                    w.write_str(name);
                    w.write_fixed(entry.last_touched.as_bytes());
                    write_id(&mut w, entry.children.as_ref());
                }
            }
            Self::Split(ways) => {
                w.write_u8(1);
                ways.iter().for_each(|id| write_id(&mut w, id.as_ref()));
            }
        }
        w.into_vec()
    }

    fn decode(bytes: &[u8]) -> Result<Self, DeriveError> {
        let mut r = CanonicalReader::new(bytes)?;
        if r.read_u8()? != NODE_VERSION {
            return Err(CoreError::Decode("unsupported path history version".to_string()).into());
        }
        let node = if r.read_u8()? == 0 {
            let mut entries = BTreeMap::new();
            for _ in 0..r.read_count(MAX_NODE_ENTRIES)? {
                let name = r.read_string(MAX_SEGMENT_BYTES)?;
                let last_touched = ObjectId::from_bytes(r.read_fixed::<32>()?);
                let children = read_id(&mut r)?;
                let entry = HistoryEntry {
                    last_touched,
                    children,
                };
                entries.insert(name, entry);
            }
            Self::Names(entries)
        } else {
            let mut ways = Box::new([None; WAYS]);
            for way in ways.iter_mut() {
                *way = read_id(&mut r)?;
            }
            Self::Split(ways)
        };
        r.ensure_finished()?;
        Ok(node)
    }
}

fn find_name(
    root: Option<ObjectId>,
    name: &str,
    load: impl Fn(&ObjectId) -> Result<HistoryNode, DeriveError>,
) -> Result<Option<HistoryEntry>, DeriveError> {
    let mut next = root;
    for depth in 0..=DEEPEST {
        let Some(id) = next else {
            return Ok(None);
        };
        match load(&id)? {
            HistoryNode::Names(mut entries) => return Ok(entries.remove(name)),
            HistoryNode::Split(ways) => next = ways[way(name, depth)],
        }
    }
    Ok(None)
}

pub struct HistoryStager<'a> {
    cas: &'a SegmentCas,
    nodes: HashMap<ObjectId, HistoryNode>,
    pending: Vec<(ObjectKind, Vec<u8>)>,
    made: Vec<ObjectId>,
}

impl HistoryStager<'_> {
    fn load(&self, id: &ObjectId) -> Result<HistoryNode, DeriveError> {
        match self.nodes.get(id) {
            Some(node) => Ok(node.clone()),
            None => HistoryNode::decode(&self.cas.get(id)?.data),
        }
    }

    fn touch(
        &mut self,
        base: Option<ObjectId>,
        paths: &[&str],
        changeset: ObjectId,
    ) -> Result<ObjectId, DeriveError> {
        let mut below: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for path in paths {
            match path.split_once('/') {
                Some((head, tail)) => below.entry(head).or_default().push(tail),
                None => {
                    below.entry(path).or_default();
                }
            }
        }
        let mut names = BTreeMap::new();
        for (name, tails) in below {
            let previous = find_name(base, name, |id| self.load(id))?.and_then(|e| e.children);
            let children = if tails.is_empty() {
                previous
            } else {
                Some(self.touch(previous, &tails, changeset)?)
            };
            let entry = HistoryEntry {
                last_touched: changeset,
                children,
            };
            names.insert(name.to_string(), entry);
        }
        self.store(base, 0, names)
    }

    fn store(
        &mut self,
        base: Option<ObjectId>,
        depth: usize,
        fresh: BTreeMap<String, HistoryEntry>,
    ) -> Result<ObjectId, DeriveError> {
        let held = match base {
            Some(id) => self.load(&id)?,
            None => HistoryNode::Names(BTreeMap::new()),
        };
        let (mut ways, spread) = match held {
            HistoryNode::Split(ways) => (ways, fresh),
            HistoryNode::Names(mut entries) => {
                entries.extend(fresh);
                if entries.len() <= MOST_NAMES || depth >= DEEPEST {
                    return Ok(self.save(HistoryNode::Names(entries)));
                }
                (Box::new([None; WAYS]), entries)
            }
        };
        let mut parts: BTreeMap<usize, BTreeMap<String, HistoryEntry>> = BTreeMap::new();
        for (name, entry) in spread {
            parts.entry(way(&name, depth)).or_default().insert(name, entry);
        }
        for (at, part) in parts {
            ways[at] = Some(self.store(ways[at], depth + 1, part)?);
        }
        Ok(self.save(HistoryNode::Split(ways)))
    }

    fn save(&mut self, node: HistoryNode) -> ObjectId {
        let encoded = node.encode();
        let id = hash_domain(HashDomain::Derived, &encoded);
        if let std::collections::hash_map::Entry::Vacant(slot) = self.nodes.entry(id) {
            slot.insert(node);
            self.pending.push((ObjectKind::Derived, encoded));
            self.made.push(id);
        }
        id
    }
}

pub struct HistoryOf;

impl Stage for HistoryStager<'_> {
    fn take_pending(&mut self) -> Vec<(ObjectKind, Vec<u8>)> {
        self.nodes.clear();
        std::mem::take(&mut self.pending)
    }
}

impl Derived for HistoryOf {
    const SLOT: DerivedSlot = DerivedSlot::PathHistory;
    const WHEN: When = When::AfterLanding;
    type Known = Changeset;
    type Stage<'a> = HistoryStager<'a>;

    fn stage(engine: &DerivationEngine) -> Self::Stage<'_> {
        HistoryStager {
            cas: engine.cas(),
            nodes: HashMap::new(),
            pending: Vec::new(),
            made: Vec::new(),
        }
    }

    fn plan(
        engine: &DerivationEngine,
        wanted: &Wanted,
    ) -> Result<Plan<Self::Known>, DeriveError> {
        let known = engine.cas().get_changeset(&wanted.of)?;
        Ok(Plan {
            needs: known.parents.first().copied().map(Wanted::plain).into_iter().collect(),
            known,
        })
    }

    fn make(
        _: &DerivationEngine,
        stage: &mut Self::Stage<'_>,
        wanted: &Wanted,
        change: Self::Known,
        from: &[ObjectId],
    ) -> Result<Made, DeriveError> {
        let paths: Vec<&str> = change.mutations.keys().map(RepoPath::as_str).collect();
        let id = stage.touch(from.first().copied(), &paths, wanted.of)?;
        Ok(Made {
            id,
            parts: std::mem::take(&mut stage.made),
        })
    }
}

pub fn last_touched(
    cas: &SegmentCas,
    history_root: &ObjectId,
    path: &RepoPath,
) -> Result<Option<ObjectId>, DeriveError> {
    let mut node_id = Some(*history_root);
    let mut found = None;
    for part in path.components() {
        let load = |id: &ObjectId| HistoryNode::decode(&cas.get(id)?.data);
        let Some(entry) = find_name(node_id, part, load)? else {
            return Ok(None);
        };
        node_id = entry.children;
        found = Some(entry.last_touched);
    }
    Ok(found)
}

pub fn find_last_touch(
    cas: &SegmentCas,
    from: &ObjectId,
    path: &RepoPath,
) -> Result<Option<ObjectId>, DeriveError> {
    let mut cursor = Some(*from);
    while let Some(id) = cursor {
        let change = cas.get_changeset(&id)?;
        let touches = |touched: &RepoPath| touched.matches_prefix(path);
        if change.mutations.keys().any(touches) {
            return Ok(Some(id));
        }
        cursor = change.parents.first().copied();
    }
    Ok(None)
}

fn merged_from(
    engine: &DerivationEngine,
    change: &Changeset,
    path: &RepoPath,
) -> Result<Option<ObjectId>, DeriveError> {
    let Some(made) = change.mutations.get(path).and_then(FileMutation::file_entry) else {
        return Ok(None);
    };
    for parent in change.parents.iter().skip(1) {
        let tree = engine.derive_tree_manifest(parent)?;
        let held = TreeManifestEngine::lookup_path(engine.cas(), &tree, path)?;
        if held.is_some_and(|file| (file.blob_id, file.mode, file.size) == made) {
            return Ok(Some(*parent));
        }
    }
    Ok(None)
}

pub fn walk_path_log(
    engine: &DerivationEngine,
    tip_changeset: &ObjectId,
    path: &RepoPath,
    limit: usize,
    follow: &dyn Fn(&RepoPath) -> bool,
) -> Result<Vec<ObjectId>, DeriveError> {
    let mut out = Vec::new();
    let mut path = path.clone();
    let mut cursor = Some(*tip_changeset);
    while let Some(current) = cursor {
        if out.len() >= limit {
            break;
        }
        let Some(touching) = engine.last_touched(&current, &path)? else {
            break;
        };
        let change = engine.cas().get_changeset(&touching)?;
        if let Some(source) = merged_from(engine, &change, &path)? {
            cursor = Some(source);
            continue;
        }
        out.push(touching);
        cursor = change.parents.first().copied();
        if let Some(copied) = engine.copies_of(&touching)?.remove(&path)
            && follow(&copied.source)
        {
            path = copied.source;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oaktree_storage::SegmentCasConfig;

    #[test]
    fn a_large_directory_costs_little_to_change() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let cas = SegmentCas::open(dir.path(), SegmentCasConfig::default())?;
        let mut stager = HistoryStager {
            cas: &cas,
            nodes: HashMap::new(),
            pending: Vec::new(),
            made: Vec::new(),
        };
        let change = |n: usize| hash_domain(HashDomain::Token, &n.to_le_bytes());
        let names: Vec<String> = (0..20_000).map(|n| format!("big/file{n}.txt")).collect();
        let paths: Vec<&str> = names.iter().map(String::as_str).collect();
        let first = stager.touch(None, &paths, change(1))?;
        let written = stager.pending.len();
        let second = stager.touch(Some(first), &["big/file77.txt", "small.txt"], change(2))?;
        let bytes: usize = stager.pending[written..].iter().map(|(_, raw)| raw.len()).sum();
        assert!(bytes < 40_000, "{bytes}");
        cas.put_batch(&stager.pending)?;
        for (path, root, wanted) in [
            ("big/file77.txt", first, Some(change(1))),
            ("big/file77.txt", second, Some(change(2))),
            ("big/file78.txt", second, Some(change(1))),
            ("big", second, Some(change(2))),
            ("small.txt", second, Some(change(2))),
            ("small.txt", first, None),
            ("big/none.txt", second, None),
        ] {
            assert_eq!(last_touched(&cas, &root, &RepoPath::new(path)?)?, wanted, "{path}");
        }
        Ok(())
    }
}
