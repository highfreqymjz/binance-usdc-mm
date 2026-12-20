//! Rebuildable backing for immutable booking blocks. Ledger writes embed every
//! block. An open file descriptor is never a recovery dependency.
use super::{BLOCK_BYTES, BookingBlock};
use crate::Result;
use crate::history_file::{Segment, storage_error};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{MapAccess, Visitor},
    ser::SerializeMap,
};
use std::{fmt, os::unix::fs::FileExt, sync::Arc};
const MAX_RECORD: usize = (BLOCK_BYTES as usize) * 2 + 1024;

#[derive(Clone, Debug)]
struct Extent {
    segment: Arc<Segment>,
    end: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct BookingArchive {
    extents: imbl::Vector<Extent>,
    pub(super) last: Option<u64>,
    count: usize,
}

impl BookingArchive {
    // A length or a sequence alone cannot distinguish two branched histories.
    pub(crate) fn same_blocks(&self, other: &Self) -> bool {
        self.count == other.count && self.last == other.last
            && self.extents.len() == other.extents.len()
            && self.extents.iter().zip(&other.extents).all(|(a,b)|
                a.end == b.end && Arc::ptr_eq(&a.segment, &b.segment))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(super) fn push(&mut self, first: u64, block: &BookingBlock) -> Result<()> {
        if self.last.is_some_and(|prior| first <= prior)
            || first > block.last
            || block.bytes > BLOCK_BYTES
            || block.data.len() > 2 * BLOCK_BYTES as usize
        {
            return Err("invalid booking archive block boundary".into());
        }
        let bytes = serde_json::to_vec(&(first, block)).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_RECORD {
            return Err("oversized booking archive record".into());
        }
        let count = self
            .count
            .checked_add(1)
            .ok_or("booking archive count overflow")?;
        // Cloned states may branch. Only the state owning the physical tail
        // extends it. A competing branch gets a fresh extent after its prefix.
        let extended = if let Some(tail) = self.extents.back_mut() {
            if let Some(end) = tail.segment.append(tail.end, &bytes)? {
                tail.end = end;
                true
            } else {
                false
            }
        } else {
            false
        };
        if !extended {
            let segment = Segment::new()?;
            let end = segment
                .append(0, &bytes)?
                .ok_or("new booking segment already used")?;
            self.extents.push_back(Extent { segment, end });
        }
        self.count = count;
        self.last = Some(block.last);
        Ok(())
    }

    pub(super) fn visit(
        &self,
        mut visit: impl FnMut(u64, &BookingBlock) -> Result<()>,
    ) -> Result<()> {
        let mut buffer = Vec::new();
        let mut count = 0usize;
        let mut last = None;
        for extent in &self.extents {
            let mut offset = 0u64;
            while offset < extent.end {
                let mut header = [0; 4];
                extent
                    .segment
                    .file
                    .read_exact_at(&mut header, offset)
                    .map_err(storage_error)?;
                let size = u32::from_le_bytes(header) as usize;
                let payload = offset
                    .checked_add(4)
                    .ok_or("booking archive offset overflow")?;
                offset = payload
                    .checked_add(size as u64)
                    .ok_or("booking archive size overflow")?;
                if size > MAX_RECORD || offset > extent.end {
                    return Err(storage_error("invalid booking archive frame"));
                }
                buffer.resize(size, 0);
                extent
                    .segment
                    .file
                    .read_exact_at(&mut buffer, payload)
                    .map_err(storage_error)?;
                let (first, block): (u64, BookingBlock) =
                    serde_json::from_slice(&buffer).map_err(storage_error)?;
                if last.is_some_and(|prior| first <= prior) || first > block.last {
                    return Err(storage_error("booking archive sequence mismatch"));
                }
                visit(first, &block)?;
                count += 1;
                last = Some(block.last);
            }
        }
        if count != self.count || last != self.last {
            return Err(storage_error("incomplete booking archive"));
        }
        Ok(())
    }
}

impl Serialize for BookingArchive {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.count))?;
        self.visit(|key, block| map.serialize_entry(&key, block).map_err(|e| e.to_string()))
            .map_err(serde::ser::Error::custom)?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for BookingArchive {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct Blocks;
        impl<'de> Visitor<'de> for Blocks {
            type Value = BookingArchive;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("booking blocks in ascending WAL sequence")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<BookingArchive, M::Error> {
                let mut archive = BookingArchive::default();
                while let Some((key, block)) = map.next_entry::<u64, BookingBlock>()? {
                    archive
                        .push(key, &block)
                        .map_err(serde::de::Error::custom)?;
                }
                Ok(archive)
            }
        }
        deserializer.deserialize_map(Blocks)
    }
}
