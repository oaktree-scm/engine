use oaktree_core::{CanonicalReader, CanonicalWriter, CoreError};

const BITS_EACH: usize = 6;
const PROBES: u32 = 3;
const LARGEST_FILTER: usize = 64 * 1024;

pub fn trigrams(text: &[u8]) -> Vec<u32> {
    let mut found: Vec<u32> = text
        .windows(3)
        .map(|part| {
            let [a, b, c] = [part[0], part[1], part[2]].map(|byte| byte.to_ascii_lowercase());
            u32::from_be_bytes([0, a, b, c])
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    found
}

pub fn holds_all(held: &[u32], wanted: &[u32]) -> bool {
    wanted.iter().all(|one| held.binary_search(one).is_ok())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter(Vec<u8>);

fn probes(trigram: u32, bits: usize) -> impl Iterator<Item = usize> {
    let mixed = (u64::from(trigram) + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let (first, step) = ((mixed >> 32) as u32, (mixed as u32) | 1);
    (0..PROBES).map(move |n| first.wrapping_add(n.wrapping_mul(step)) as usize % bits)
}

impl Filter {
    pub fn of(text: &[u8]) -> Self {
        let found = trigrams(text);
        let bytes = (found.len() * BITS_EACH).div_ceil(8).clamp(1, LARGEST_FILTER);
        let mut held = vec![0u8; bytes];
        for bit in found.into_iter().flat_map(|one| probes(one, bytes * 8)) {
            held[bit / 8] |= 1 << (bit % 8);
        }
        Self(held)
    }

    pub fn may_hold(&self, wanted: &[u32]) -> bool {
        let bits = self.0.len() * 8;
        let set = |bit: usize| self.0[bit / 8] & (1 << (bit % 8)) != 0;
        wanted.iter().all(|one| probes(*one, bits).all(set))
    }

    pub fn write(&self, w: &mut CanonicalWriter) {
        w.write_bytes(&self.0);
    }

    pub fn read(r: &mut CanonicalReader<'_>) -> Result<Self, CoreError> {
        let held = r.read_bytes(LARGEST_FILTER)?;
        if held.is_empty() {
            return Err(CoreError::Decode("an index filter is empty".to_string()));
        }
        Ok(Self(held.to_vec()))
    }
}
