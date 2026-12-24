use oaktree_core::BlobDescriptor;
use oaktree_crypto::ObjectId;
use oaktree_storage::{SegmentCas, StorageError};
use std::sync::{Arc, Mutex, PoisonError};

const FETCH_AHEAD: usize = 32;

struct Part {
    id: ObjectId,
    from: u64,
    size: u64,
}

pub struct Contents {
    parts: Vec<Part>,
    lately: Mutex<Option<(usize, Arc<Vec<u8>>)>>,
}

impl Contents {
    pub fn open(cas: &SegmentCas, blob: &ObjectId) -> Result<Self, StorageError> {
        let sizes: Vec<(ObjectId, u64)> = match cas.blob_descriptor(blob)? {
            BlobDescriptor::Inline { chunk_id, size } => vec![(chunk_id, size)],
            BlobDescriptor::Chunked { chunks, .. } => {
                chunks.iter().map(|chunk| (chunk.chunk_id, u64::from(chunk.len))).collect()
            }
        };
        let mut start = 0;
        let parts = sizes
            .into_iter()
            .map(|(id, size)| {
                let from = start;
                start += size;
                Part { id, from, size }
            })
            .collect();
        Ok(Self {
            parts,
            lately: Mutex::default(),
        })
    }

    fn part(&self, cas: &SegmentCas, at: usize) -> Result<Arc<Vec<u8>>, StorageError> {
        let mut lately = self.lately.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((held, bytes)) = &*lately
            && *held == at
        {
            return Ok(Arc::clone(bytes));
        }
        let ahead: Vec<ObjectId> =
            self.parts[at..].iter().take(FETCH_AHEAD).map(|part| part.id).collect();
        cas.bring(&ahead)?;
        let bytes = Arc::new(cas.get(&self.parts[at].id)?.data);
        *lately = Some((at, Arc::clone(&bytes)));
        Ok(bytes)
    }

    pub fn read(&self, cas: &SegmentCas, offset: u64, size: u32) -> Result<Vec<u8>, StorageError> {
        let size = size as usize;
        let mut out = Vec::with_capacity(size);
        let mut at = self.parts.partition_point(|part| part.from + part.size <= offset);
        while at < self.parts.len() && out.len() < size {
            let bytes = self.part(cas, at)?;
            let from = (offset + out.len() as u64).saturating_sub(self.parts[at].from);
            let rest = usize::try_from(from).ok().and_then(|from| bytes.get(from..)).unwrap_or(&[]);
            out.extend_from_slice(&rest[..rest.len().min(size - out.len())]);
            at += 1;
        }
        Ok(out)
    }
}
