use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub const ROOT: u64 = 1;

struct Name {
    parent: u64,
    name: OsString,
    attached: bool,
    lookups: u64,
    children: HashMap<OsString, u64>,
}

pub struct Names {
    all: HashMap<u64, Name>,
    next: u64,
}

impl Default for Names {
    fn default() -> Self {
        let root = Name {
            parent: ROOT,
            name: OsString::new(),
            attached: true,
            lookups: 1,
            children: HashMap::new(),
        };
        Self {
            all: HashMap::from([(ROOT, root)]),
            next: ROOT + 1,
        }
    }
}

impl Names {
    pub fn path(&self, mut ino: u64) -> Option<PathBuf> {
        let mut parts = Vec::new();
        while ino != ROOT {
            let held = self.all.get(&ino).filter(|held| held.attached)?;
            parts.push(&held.name);
            ino = held.parent;
        }
        Some(parts.into_iter().rev().collect())
    }

    pub fn parent(&self, ino: u64) -> u64 {
        self.all.get(&ino).map_or(ROOT, |held| held.parent)
    }

    pub fn looked_up(&mut self, parent: u64, name: &OsStr) -> u64 {
        let known = self.all.get(&parent).and_then(|above| above.children.get(name)).copied();
        let ino = known.unwrap_or_else(|| {
            let ino = self.next;
            self.next += 1;
            self.all.insert(
                ino,
                Name {
                    parent,
                    name: name.to_os_string(),
                    attached: true,
                    lookups: 0,
                    children: HashMap::new(),
                },
            );
            if let Some(above) = self.all.get_mut(&parent) {
                above.children.insert(name.to_os_string(), ino);
            }
            ino
        });
        if let Some(held) = self.all.get_mut(&ino) {
            held.lookups += 1;
        }
        ino
    }

    pub fn forget(&mut self, ino: u64, times: u64) {
        if let Some(held) = self.all.get_mut(&ino) {
            held.lookups = held.lookups.saturating_sub(times);
        }
        self.drop_unused(ino);
    }

    fn drop_unused(&mut self, mut ino: u64) {
        while ino != ROOT
            && self.all.get(&ino).is_some_and(|held| held.lookups == 0 && held.children.is_empty())
            && let Some(held) = self.all.remove(&ino)
        {
            if held.attached
                && let Some(above) = self.all.get_mut(&held.parent)
            {
                above.children.remove(&held.name);
            }
            ino = held.parent;
        }
    }

    pub fn detach(&mut self, parent: u64, name: &OsStr) -> Option<u64> {
        let ino = self.all.get_mut(&parent)?.children.remove(name)?;
        if let Some(held) = self.all.get_mut(&ino) {
            held.attached = false;
        }
        self.drop_unused(ino);
        Some(ino)
    }

    pub fn rename(&mut self, from: (u64, &OsStr), to: (u64, &OsStr)) {
        self.detach(to.0, to.1);
        let moved = self.all.get_mut(&from.0).and_then(|above| above.children.remove(from.1));
        let Some(ino) = moved else {
            return;
        };
        if let Some(held) = self.all.get_mut(&ino) {
            held.parent = to.0;
            held.name = to.1.to_os_string();
        }
        if let Some(above) = self.all.get_mut(&to.0) {
            above.children.insert(to.1.to_os_string(), ino);
        }
        self.drop_unused(from.0);
    }

    pub fn find(&self, path: &Path) -> Option<(u64, u64)> {
        let mut at = (ROOT, ROOT);
        for part in path {
            let next = *self.all.get(&at.1)?.children.get(part)?;
            at = (at.1, next);
        }
        Some(at)
    }
}
