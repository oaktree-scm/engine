use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use oaktree_core::{
    CanonicalReader, CanonicalWriter, Changeset, CoreError, FileMode, FileMutation,
    MAX_SEGMENT_BYTES, ObjectKind, RepoPath,
};
use oaktree_crypto::{HashDomain, ObjectId, hash_domain};
use oaktree_storage::{DerivedSlot, MvccCatalog, SegmentCas};
use serde::{Deserialize, Serialize};
use crate::derived::{Derived, Made, Plan, Stage, Wanted, When};
use crate::{DerivationEngine, DeriveError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub blob_id: ObjectId,
    pub mode: FileMode,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DirEntry {
    File(FileEntry),
    Subdir { tree_id: ObjectId },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryNode {
    pub entries: BTreeMap<String, DirEntry>,
}

impl DirectoryNode {
    pub fn encode_canonical(&self) -> Vec<u8> {
        let mut w = CanonicalWriter::with_capacity(16 + self.entries.len() * 64);
        w.write_u8(1);
        w.write_u32(self.entries.len() as u32);
        for (name, entry) in &self.entries {
            w.write_str(name);
            match entry {
                DirEntry::File(fe) => {
                    w.write_u8(1);
                    w.write_fixed(fe.blob_id.as_bytes());
                    w.write_u8(fe.mode.to_tag());
                    w.write_u64(fe.size);
                }
                DirEntry::Subdir { tree_id } => {
                    w.write_u8(2);
                    w.write_fixed(tree_id.as_bytes());
                }
            }
        }
        w.into_vec()
    }

    pub fn decode_canonical(bytes: &[u8]) -> Result<Self, DeriveError> {
        let mut r = CanonicalReader::new(bytes)?;
        let ver = r.read_u8()?;
        if ver != 1 {
            return Err(DeriveError::Core(oaktree_core::CoreError::Decode(
                "invalid directory node version".to_string(),
            )));
        }
        let count = r.read_count(MOST_NAMES_IN_A_FOLDER)?;
        let mut entries = BTreeMap::new();
        for _ in 0..count {
            let name = r.read_string(MAX_SEGMENT_BYTES)?;
            let tag = r.read_u8()?;
            let entry = match tag {
                1 => {
                    let blob_id = ObjectId::from_bytes(r.read_fixed::<32>()?);
                    let mode = FileMode::from_tag(r.read_u8()?)?;
                    let size = r.read_u64()?;
                    DirEntry::File(FileEntry {
                        blob_id,
                        mode,
                        size,
                    })
                }
                2 => {
                    let tree_id = ObjectId::from_bytes(r.read_fixed::<32>()?);
                    DirEntry::Subdir { tree_id }
                }
                _ => {
                    return Err(DeriveError::Core(oaktree_core::CoreError::Decode(
                        "invalid dir entry tag".to_string(),
                    )))
                }
            };
            entries.insert(name, entry);
        }
        r.ensure_finished()?;
        Ok(Self { entries })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TreeDiffChange {
    Added(FileEntry),
    Modified { old: FileEntry, new: FileEntry },
    Deleted(FileEntry),
}

pub type DerivedRecord = (DerivedSlot, ObjectId, String, ObjectId);

const MOST_NAMES_IN_A_FOLDER: usize = 500_000;
const MOST_ENTRIES_KEPT: usize = 200_000;

#[derive(Default)]
struct ReadBefore {
    directories: HashMap<ObjectId, Arc<DirectoryNode>>,
    entries: usize,
}

pub struct TreeStager<'a> {
    cas: &'a SegmentCas,
    directories: HashMap<ObjectId, Arc<DirectoryNode>>,
    read_before: RefCell<ReadBefore>,
    blobs: HashMap<ObjectId, Vec<u8>>,
    pending: Vec<(ObjectKind, Vec<u8>)>,
}

impl<'a> TreeStager<'a> {
    pub fn new(cas: &'a SegmentCas) -> Self {
        Self {
            cas,
            directories: HashMap::new(),
            read_before: RefCell::default(),
            blobs: HashMap::new(),
            pending: Vec::new(),
        }
    }

    pub fn cas(&self) -> &'a SegmentCas {
        self.cas
    }

    pub fn take_pending(&mut self) -> Vec<(ObjectKind, Vec<u8>)> {
        std::mem::take(&mut self.pending)
    }

    pub fn stage_blob(&mut self, bytes: Vec<u8>) -> ObjectId {
        let (id, objects) = self.cas.encode_blob(&bytes);
        if !self.blobs.contains_key(&id) {
            self.pending.extend(objects);
            self.blobs.insert(id, bytes);
        }
        id
    }

    pub fn blob_bytes(&self, id: &ObjectId) -> Result<Vec<u8>, DeriveError> {
        match self.blobs.get(id) {
            Some(bytes) => Ok(bytes.clone()),
            None => Ok(self.cas.get_blob_bytes(id)?),
        }
    }

    pub fn bring(&self, trees: &[ObjectId]) -> Result<(), DeriveError> {
        let stored: Vec<ObjectId> = trees
            .iter()
            .filter(|id| !self.directories.contains_key(id))
            .copied()
            .collect();
        Ok(self.cas.bring(&stored)?)
    }

    pub fn directory(&self, id: &ObjectId) -> Result<Arc<DirectoryNode>, DeriveError> {
        let mut read = self.read_before.borrow_mut();
        if let Some(node) = self.directories.get(id).or_else(|| read.directories.get(id)) {
            return Ok(Arc::clone(node));
        }
        let node = Arc::new(TreeManifestEngine::load_dir(self.cas, id)?);
        if read.entries > MOST_ENTRIES_KEPT {
            *read = ReadBefore::default();
        }
        read.entries += node.entries.len();
        read.directories.insert(*id, Arc::clone(&node));
        Ok(node)
    }

    pub fn entry_at(
        &self,
        root: Option<&ObjectId>,
        path: &str,
    ) -> Result<Option<DirEntry>, DeriveError> {
        let Some(root) = root else {
            return Ok(None);
        };
        let mut current = DirEntry::Subdir { tree_id: *root };
        for part in path.split('/') {
            let DirEntry::Subdir { tree_id } = current else {
                return Ok(None);
            };
            match self.directory(&tree_id)?.entries.get(part) {
                Some(next) => current = *next,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }

    pub fn file_at(
        &self,
        root: Option<&ObjectId>,
        path: &RepoPath,
    ) -> Result<Option<FileEntry>, DeriveError> {
        Ok(match self.entry_at(root, path.as_str())? {
            Some(DirEntry::File(file)) => Some(file),
            _ => None,
        })
    }

    pub fn in_the_way(
        &self,
        root: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<RepoPath>, DeriveError> {
        let mut place = Some(path.clone());
        while let Some(here) = place {
            match self.entry_at(Some(root), here.as_str())? {
                Some(DirEntry::File(_)) if here != *path => return Ok(Some(here)),
                Some(DirEntry::Subdir { .. }) if here == *path => return Ok(Some(here)),
                Some(_) => return Ok(None),
                None => place = here.parent(),
            }
        }
        Ok(None)
    }

    pub fn files_under(
        &self,
        root: &ObjectId,
        path: &RepoPath,
    ) -> Result<BTreeMap<RepoPath, FileEntry>, DeriveError> {
        match self.entry_at(Some(root), path.as_str())? {
            None => Ok(BTreeMap::new()),
            Some(DirEntry::File(file)) => Ok(BTreeMap::from([(path.clone(), file)])),
            Some(DirEntry::Subdir { tree_id }) => {
                let mut files = BTreeMap::new();
                for (below, change) in TreeManifestEngine::diff_staged(self, None, Some(&tree_id))? {
                    if let TreeDiffChange::Added(file) = change {
                        files.insert(path.join(below.as_str())?, file);
                    }
                }
                Ok(files)
            }
        }
    }

    pub fn apply(
        &mut self,
        base: Option<ObjectId>,
        mutations: &BTreeMap<RepoPath, FileMutation>,
    ) -> Result<ObjectId, DeriveError> {
        let ops: Vec<(&str, &FileMutation)> =
            mutations.iter().map(|(p, m)| (p.as_str(), m)).collect();
        let mut collisions = Vec::new();
        let root = self.apply_directory(base, "", &ops, &mut collisions)?;
        if !collisions.is_empty() {
            collisions.sort();
            collisions.dedup();
            return Err(DeriveError::PathCollision(collisions));
        }
        Ok(match root {
            Some(id) => id,
            None => self.stage_directory(DirectoryNode::default())?,
        })
    }

    fn stage_directory(&mut self, node: DirectoryNode) -> Result<ObjectId, DeriveError> {
        if node.entries.len() > MOST_NAMES_IN_A_FOLDER {
            return Err(DeriveError::Core(CoreError::TooLarge(format!(
                "one folder may hold at most {MOST_NAMES_IN_A_FOLDER} names, not {}",
                node.entries.len()
            ))));
        }
        let encoded = node.encode_canonical();
        let id = hash_domain(HashDomain::Tree, &encoded);
        if let std::collections::hash_map::Entry::Vacant(slot) = self.directories.entry(id) {
            slot.insert(Arc::new(node));
            self.pending.push((ObjectKind::TreeNode, encoded));
        }
        Ok(id)
    }

    fn apply_directory(
        &mut self,
        base: Option<ObjectId>,
        prefix: &str,
        ops: &[(&str, &FileMutation)],
        collisions: &mut Vec<RepoPath>,
    ) -> Result<Option<ObjectId>, DeriveError> {
        let mut dir = match base {
            Some(id) => DirectoryNode::clone(&*self.directory(&id)?),
            None => DirectoryNode::default(),
        };
        let mut writes: Vec<(&str, FileEntry)> = Vec::new();
        let mut children: BTreeMap<&str, Vec<(&str, &FileMutation)>> = BTreeMap::new();

        for (path, mutation) in ops {
            match (path.split_once('/'), mutation) {
                (Some((head, tail)), _) => children.entry(head).or_default().push((tail, mutation)),
                (None, FileMutation::Delete) => {
                    if matches!(dir.entries.get(*path), Some(DirEntry::File(_))) {
                        dir.entries.remove(*path);
                    }
                }
                (
                    None,
                    FileMutation::Upsert {
                        blob_id,
                        mode,
                        size,
                    }
                    | FileMutation::Copy {
                        blob_id,
                        mode,
                        size,
                        ..
                    },
                ) => writes.push((
                    path,
                    FileEntry {
                        blob_id: *blob_id,
                        mode: *mode,
                        size: *size,
                    },
                )),
            }
        }

        for (name, child_ops) in children {
            let child_base = match dir.entries.get(name) {
                Some(DirEntry::Subdir { tree_id }) => Some(*tree_id),
                Some(DirEntry::File(_)) => {
                    if child_ops.iter().any(|(_, m)| !matches!(m, FileMutation::Delete)) {
                        collisions.push(RepoPath::new(join_path(prefix, name))?);
                    }
                    continue;
                }
                None => None,
            };
            let child_prefix = join_path(prefix, name);
            match self.apply_directory(child_base, &child_prefix, &child_ops, collisions)? {
                Some(tree_id) => {
                    dir.entries
                        .insert(name.to_string(), DirEntry::Subdir { tree_id });
                }
                None => {
                    dir.entries.remove(name);
                }
            }
        }

        for (name, file) in writes {
            if matches!(dir.entries.get(name), Some(DirEntry::Subdir { .. })) {
                collisions.push(RepoPath::new(join_path(prefix, name))?);
                continue;
            }
            dir.entries.insert(name.to_string(), DirEntry::File(file));
        }

        if dir.entries.is_empty() {
            Ok(None)
        } else {
            Ok(Some(self.stage_directory(dir)?))
        }
    }
}

fn join_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

fn told_tree(
    cas: &SegmentCas,
    catalog: &MvccCatalog,
    change: &ObjectId,
) -> Result<Option<ObjectId>, DeriveError> {
    let Some(source) = cas.upstream().server() else {
        return Ok(None);
    };
    if cas.contains(change) {
        let computable = match cas.get_changeset(change)?.parents.first() {
            Some(parent) => {
                catalog.get_derived(DerivedSlot::TreeManifest, parent, "")?.is_some()
            }
            None => true,
        };
        if computable {
            return Ok(None);
        }
    }
    Ok(source.past(change, 1)?.map(|past| past.tree))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct View<'a> {
    pub cones: &'a [RepoPath],
    pub hidden: &'a [RepoPath],
}

impl View<'_> {
    pub fn is_hidden(&self, path: &RepoPath) -> bool {
        self.hidden.iter().any(|hidden| path.matches_prefix(hidden))
    }

    pub fn shows(&self, path: &RepoPath) -> bool {
        !self.is_hidden(path)
            && (self.cones.is_empty() || self.cones.iter().any(|cone| path.matches_prefix(cone)))
    }

    fn enters(&self, directory: &RepoPath) -> bool {
        self.shows(directory)
            || (!self.is_hidden(directory)
                && self.cones.iter().any(|cone| cone.matches_prefix(directory)))
    }
}

fn split_entry(entry: Option<DirEntry>) -> (Option<FileEntry>, Option<ObjectId>) {
    match entry {
        Some(DirEntry::File(file)) => (Some(file), None),
        Some(DirEntry::Subdir { tree_id }) => (None, Some(tree_id)),
        None => (None, None),
    }
}

pub enum TreeBasis {
    Told(ObjectId),
    Apply(Box<Changeset>),
}

pub struct TreeOf;

impl Stage for TreeStager<'_> {
    fn take_pending(&mut self) -> Vec<(ObjectKind, Vec<u8>)> {
        TreeStager::take_pending(self)
    }
}

impl Derived for TreeOf {
    const SLOT: DerivedSlot = DerivedSlot::TreeManifest;
    const WHEN: When = When::OnDemand;
    type Known = TreeBasis;
    type Stage<'a> = TreeStager<'a>;

    fn stage(engine: &DerivationEngine) -> Self::Stage<'_> {
        TreeStager::new(engine.cas())
    }

    fn plan(
        engine: &DerivationEngine,
        wanted: &Wanted,
    ) -> Result<Plan<Self::Known>, DeriveError> {
        if let Some(told) = told_tree(engine.cas(), engine.catalog(), &wanted.of)? {
            return Ok(Plan {
                known: TreeBasis::Told(told),
                needs: Vec::new(),
            });
        }
        let change = engine.cas().get_changeset(&wanted.of)?;
        Ok(Plan {
            needs: change.parents.first().copied().map(Wanted::plain).into_iter().collect(),
            known: TreeBasis::Apply(Box::new(change)),
        })
    }

    fn make(
        _: &DerivationEngine,
        stage: &mut Self::Stage<'_>,
        _: &Wanted,
        known: Self::Known,
        from: &[ObjectId],
    ) -> Result<Made, DeriveError> {
        Ok(Made::whole(match known {
            TreeBasis::Told(tree) => tree,
            TreeBasis::Apply(change) => stage.apply(from.first().copied(), &change.mutations)?,
        }))
    }
}

pub fn directories_changed(
    cas: &SegmentCas,
    before: Option<&ObjectId>,
    tree: &ObjectId,
) -> Result<Vec<ObjectId>, DeriveError> {
    let mut changed = Vec::new();
    let mut waiting = vec![(before.copied(), *tree)];
    while let Some((old, new)) = waiting.pop() {
        if old == Some(new) {
            continue;
        }
        changed.push(new);
        let old = match old {
            Some(old) => TreeManifestEngine::load_dir(cas, &old)?.entries,
            None => BTreeMap::new(),
        };
        for (name, entry) in TreeManifestEngine::load_dir(cas, &new)?.entries {
            if let DirEntry::Subdir { tree_id } = entry {
                waiting.push((split_entry(old.get(&name).copied()).1, tree_id));
            }
        }
    }
    Ok(changed)
}

pub struct TreeManifestEngine;

impl TreeManifestEngine {
    pub fn directories(
        cas: &SegmentCas,
        root: &ObjectId,
        view: &View<'_>,
    ) -> Result<Vec<(Option<RepoPath>, ObjectId)>, DeriveError> {
        let mut found = Vec::new();
        let mut level: Vec<(Option<RepoPath>, ObjectId)> = vec![(None, *root)];
        while !level.is_empty() {
            let ids: Vec<ObjectId> = level.iter().map(|(_, id)| *id).collect();
            cas.bring(&ids)?;
            for (directory, tree) in std::mem::take(&mut level) {
                for (name, entry) in Self::load_dir(cas, &tree)?.entries {
                    if let DirEntry::Subdir { tree_id } = entry {
                        let path = match &directory {
                            Some(directory) => directory.join(&name)?,
                            None => RepoPath::new(&name)?,
                        };
                        if view.enters(&path) {
                            level.push((Some(path), tree_id));
                        }
                    }
                }
                found.push((directory, tree));
            }
        }
        found.sort_unstable();
        Ok(found)
    }

    pub fn load_dir(cas: &SegmentCas, tree_id: &ObjectId) -> Result<DirectoryNode, DeriveError> {
        let obj = cas.get(tree_id)?;
        DirectoryNode::decode_canonical(&obj.data)
    }

    pub fn lookup_path(
        cas: &SegmentCas,
        root_tree_id: &ObjectId,
        path: &RepoPath,
    ) -> Result<Option<FileEntry>, DeriveError> {
        let mut curr_tree = *root_tree_id;
        let parts: Vec<&str> = path.components().collect();
        for (idx, part) in parts.iter().enumerate() {
            let dir = Self::load_dir(cas, &curr_tree)?;
            let Some(entry) = dir.entries.get(*part) else {
                return Ok(None);
            };
            let is_last = idx + 1 == parts.len();
            match (entry, is_last) {
                (DirEntry::File(fe), true) => return Ok(Some(*fe)),
                (DirEntry::Subdir { tree_id }, false) => curr_tree = *tree_id,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    pub fn enumerate(
        cas: &SegmentCas,
        root_tree_id: &ObjectId,
        view: &View<'_>,
    ) -> Result<BTreeMap<RepoPath, FileEntry>, DeriveError> {
        let mut out = BTreeMap::new();
        let mut level = vec![(String::new(), *root_tree_id)];
        while !level.is_empty() {
            let ids: Vec<ObjectId> = level.iter().map(|(_, id)| *id).collect();
            cas.bring(&ids)?;
            for (prefix, tree_id) in std::mem::take(&mut level) {
                for (name, entry) in Self::load_dir(cas, &tree_id)?.entries {
                    let path = RepoPath::new(join_path(&prefix, &name))?;
                    match entry {
                        DirEntry::File(file) if view.shows(&path) => {
                            out.insert(path, file);
                        }
                        DirEntry::Subdir { tree_id } if view.enters(&path) => {
                            level.push((path.to_string(), tree_id));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn diff_trees(
        cas: &SegmentCas,
        old_root: Option<&ObjectId>,
        new_root: Option<&ObjectId>,
    ) -> Result<BTreeMap<RepoPath, TreeDiffChange>, DeriveError> {
        Self::diff_view(&TreeStager::new(cas), old_root, new_root, &View::default())
    }

    pub fn diff_staged(
        stager: &TreeStager<'_>,
        old_root: Option<&ObjectId>,
        new_root: Option<&ObjectId>,
    ) -> Result<BTreeMap<RepoPath, TreeDiffChange>, DeriveError> {
        Self::diff_view(stager, old_root, new_root, &View::default())
    }

    pub fn diff_view(
        stager: &TreeStager<'_>,
        old_root: Option<&ObjectId>,
        new_root: Option<&ObjectId>,
        view: &View<'_>,
    ) -> Result<BTreeMap<RepoPath, TreeDiffChange>, DeriveError> {
        let mut out = BTreeMap::new();
        let mut level = vec![(String::new(), old_root.copied(), new_root.copied())];
        while !level.is_empty() {
            let ids: Vec<ObjectId> =
                level.iter().flat_map(|(_, old, new)| [*old, *new]).flatten().collect();
            stager.bring(&ids)?;
            for (prefix, old, new) in std::mem::take(&mut level) {
                if old == new {
                    continue;
                }
                let load = |id: Option<ObjectId>| match id {
                    Some(id) => stager.directory(&id),
                    None => Ok(Arc::default()),
                };
                let (old, new) = (load(old)?, load(new)?);
                let names: BTreeSet<&String> =
                    old.entries.keys().chain(new.entries.keys()).collect();
                for name in names {
                    let (was, is) = (old.entries.get(name).copied(), new.entries.get(name).copied());
                    if was == is {
                        continue;
                    }
                    let path = RepoPath::new(join_path(&prefix, name))?;
                    let (old_file, old_dir) = split_entry(was);
                    let (new_file, new_dir) = split_entry(is);
                    if old_dir != new_dir && view.enters(&path) {
                        level.push((path.to_string(), old_dir, new_dir));
                    }
                    let change = match (old_file, new_file) {
                        (Some(old), Some(new)) if old != new => TreeDiffChange::Modified { old, new },
                        (Some(old), None) => TreeDiffChange::Deleted(old),
                        (None, Some(new)) => TreeDiffChange::Added(new),
                        _ => continue,
                    };
                    if view.shows(&path) {
                        out.insert(path, change);
                    }
                }
            }
        }
        Ok(out)
    }
}

