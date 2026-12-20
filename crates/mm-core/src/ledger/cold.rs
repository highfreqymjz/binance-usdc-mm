//! Immutable, file-backed Patricia index over digests of full identities.
//! Each state clone owns a root. Appends copy only the search path. A
//! ledger carries reachable leaves, never process-local offsets.
use crate::{
    Result,
    history_file::{Segment, storage_error},
};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, SeqAccess, Visitor},
    ser::SerializeSeq,
};
use sha2::{Digest, Sha256};
use std::{fmt, marker::PhantomData, os::unix::fs::FileExt, sync::Arc};

#[derive(Debug, Clone, Copy)]
struct Link {
    offset: u64,
    bytes: u32,
    digest: [u8; 32],
}

impl Link {
    const SIZE: usize = 44;
    fn encode(self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.offset.to_le_bytes());
        bytes.extend_from_slice(&self.bytes.to_le_bytes());
        bytes.extend_from_slice(&self.digest);
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::SIZE {
            return Err(storage_error("invalid history link"));
        }
        Ok(Self {
            offset: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            bytes: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            digest: bytes[12..].try_into().unwrap(),
        })
    }
}

enum Node<K, V> {
    Leaf(K, V),
    Branch(u8, [Link; 2]),
}

fn first_different_bit(left: &[u8; 32], right: &[u8; 32]) -> Option<u8> {
    left.iter().zip(right).enumerate().find_map(|(byte, (left, right))| {
        let different = left ^ right;
        (different != 0).then(|| (8 * byte + different.leading_zeros() as usize) as u8)
    })
}

fn direction(hash: &[u8; 32], bit: u8) -> usize {
    usize::from((hash[usize::from(bit / 8)] >> (7 - bit % 8)) & 1)
}

#[derive(Debug, Clone)]
pub(crate) struct Index<K, V> {
    file: Option<Arc<Segment>>,
    root: Option<Link>,
    count: usize,
    marker: PhantomData<(K, V)>,
}

impl<K, V> Default for Index<K, V> {
    fn default() -> Self {
        Self {
            file: None,
            root: None,
            count: 0,
            marker: PhantomData,
        }
    }
}

impl<K, V> PartialEq for Index<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.count == other.count && self.root.map(|r| r.digest) == other.root.map(|r| r.digest)
    }
}
impl<K, V> Eq for Index<K, V> {}

impl<K, V> Index<K, V> {
    pub(crate) fn len(&self) -> usize {
        self.count
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.root.is_none()
    }
}

impl<K: Serialize + DeserializeOwned + Eq, V: Serialize + DeserializeOwned> Index<K, V> {
    fn key_hash(key: &K) -> Result<[u8; 32]> {
        Ok(Sha256::digest(serde_json::to_vec(key).map_err(|e| e.to_string())?).into())
    }

    fn read(&self, link: Link) -> Result<Node<K, V>> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(link.bytes as usize)
            .map_err(storage_error)?;
        bytes.resize(link.bytes as usize, 0);
        self.file
            .as_ref()
            .ok_or("missing history file")?
            .file
            .read_exact_at(&mut bytes, link.offset)
            .map_err(storage_error)?;
        match bytes.split_first() {
            Some((&0, body)) if <[u8; 32]>::from(Sha256::digest(&bytes)) == link.digest => {
                let (k, v) = serde_json::from_slice(body).map_err(storage_error)?;
                Ok(Node::Leaf(k, v))
            }
            Some((&1, body)) if body.len() == 1 + 2 * Link::SIZE => {
                let bit = body[0];
                let links = [
                    Link::decode(&body[1..1 + Link::SIZE])?,
                    Link::decode(&body[1 + Link::SIZE..])?,
                ];
                if Self::branch_digest(bit, links) != link.digest {
                    return Err(storage_error("history branch hash mismatch"));
                }
                Ok(Node::Branch(bit, links))
            }
            _ => Err(storage_error("history leaf or node hash mismatch")),
        }
    }

    fn branch_digest(bit: u8, links: [Link; 2]) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update([1, bit]);
        hash.update(links[0].digest);
        hash.update(links[1].digest);
        hash.finalize().into()
    }

    fn put(&mut self, bytes: &[u8], digest: [u8; 32]) -> Result<Link> {
        let length =
            u32::try_from(bytes.len()).map_err(|_| "history record exceeds address bound")?;
        if self.file.is_none() {
            self.file = Some(Segment::new()?);
        }
        let offset = self
            .file
            .as_ref()
            .ok_or("missing history file")?
            .append_record(bytes)?;
        Ok(Link {
            offset,
            bytes: length,
            digest,
        })
    }

    fn leaf(&mut self, key: &K, value: &V) -> Result<Link> {
        let mut bytes = vec![0];
        serde_json::to_writer(&mut bytes, &(key, value)).map_err(storage_error)?;
        self.put(&bytes, Sha256::digest(&bytes).into())
    }

    fn branch(&mut self, bit: u8, links: [Link; 2]) -> Result<Link> {
        let mut bytes = Vec::with_capacity(2 + 2 * Link::SIZE);
        bytes.extend_from_slice(&[1, bit]);
        links[0].encode(&mut bytes);
        links[1].encode(&mut bytes);
        self.put(&bytes, Self::branch_digest(bit, links))
    }

    pub(crate) fn get(&self, key: &K) -> Result<Option<V>> {
        let Some(mut link) = self.root else {
            return Ok(None);
        };
        let hash = Self::key_hash(key)?;
        let mut prior = None;
        loop {
            match self.read(link)? {
                Node::Leaf(old, v) => return Ok((old == *key).then_some(v)),
                Node::Branch(bit, links) => {
                    if prior.is_some_and(|p| p >= bit) {
                        return Err(storage_error("invalid history index depth"));
                    }
                    prior = Some(bit);
                    link = links[direction(&hash, bit)];
                }
            }
        }
    }

    /// Remove one resolved identity. Rebuild only the search path and
    /// publish the new root after every fallible append has succeeded.
    fn remove_leaf(&mut self, key: Option<&K>) -> Result<Option<(K, V)>> {
        let Some(mut cursor) = self.root else { return Ok(None) };
        // With no key, take the leftmost leaf for incremental migration.
        let hash = key.map(Self::key_hash).transpose()?.unwrap_or_default();
        let mut path = Vec::new();
        let value = loop {
            match self.read(cursor)? {
                Node::Leaf(old, value) if key.is_none_or(|k| k == &old) => break (old, value),
                Node::Leaf(..) => return Ok(None),
                Node::Branch(bit, pair) => {
                    if path.last().is_some_and(|&(parent, _, _)| parent >= bit) {
                        return Err(storage_error("invalid history index depth"));
                    }
                    let side = direction(&hash, bit);
                    path.push((bit, pair, side));
                    cursor = pair[side];
                }
            }
        };
        if let Some((_, pair, side)) = path.pop() {
            let mut child = pair[1 - side];
            for (bit, mut pair, side) in path.into_iter().rev() {
                pair[side] = child;
                child = self.branch(bit, pair)?;
            }
            self.root = Some(child);
            self.count -= 1;
        } else {
            *self = Self::default();
        }
        Ok(Some(value))
    }

    pub(crate) fn insert(&mut self, key: &K, value: &V) -> Result<()> {
        self.write_leaf(key, value, false)
    }

    pub(crate) fn replace(&mut self, key: &K, value: &V) -> Result<()> {
        self.write_leaf(key, value, true)
    }

    fn write_leaf(&mut self, key: &K, value: &V, replace: bool) -> Result<()> {
        let hash = Self::key_hash(key)?;
        let mut path = Vec::new();
        let mut cursor = self.root;
        let mut divergence = None;
        while let Some(link) = cursor {
            match self.read(link)? {
                Node::Branch(bit, links) => {
                    if path.last().is_some_and(|&(p, _, _)| p >= bit) {
                        return Err(storage_error("invalid history index depth"));
                    }
                    let side = direction(&hash, bit);
                    path.push((bit, links, side));
                    cursor = Some(links[side]);
                }
                Node::Leaf(old, _) => {
                    if old == *key {
                        if replace { break; }
                        return Err("duplicate archived identity".into());
                    }
                    if replace { return Err("missing archived identity".into()); }
                    let other = Self::key_hash(&old)?;
                    let bit = first_different_bit(&hash, &other)
                        .ok_or("history identity digest collision")?;
                    divergence = Some(bit);
                    break;
                }
            }
        }
        if replace && cursor.is_none() { return Err("missing archived identity".into()); }
        let mut child = self.leaf(key, value)?;
        if let Some(bit) = divergence {
            let prefix = path.partition_point(|&(p, _, _)| p < bit);
            let sibling = if prefix == 0 {
                self.root
            } else {
                let (_, links, side) = path[prefix - 1];
                Some(links[side])
            }
            .ok_or("history insertion lacks sibling")?;
            let mut pair = [sibling; 2];
            pair[direction(&hash, bit)] = child;
            child = self.branch(bit, pair)?;
            for &(bit, mut links, side) in path[..prefix].iter().rev() {
                links[side] = child;
                child = self.branch(bit, links)?;
            }
        } else if replace {
            for &(bit, mut links, side) in path.iter().rev() {
                links[side] = child;
                child = self.branch(bit, links)?;
            }
            self.root = Some(child);
            return Ok(());
        }
        let count = self
            .count
            .checked_add(1)
            .ok_or("history identity count overflow")?;
        self.root = Some(child);
        self.count = count;
        Ok(())
    }

    /// Ledger writes visit leaves in digest order. Each completed subtree is
    /// written once. Only the path to the rightmost leaf remains unfinished.
    fn restore_rows<'de, A: SeqAccess<'de>>(mut rows: A) -> std::result::Result<Self, A::Error> {
        use serde::de::Error;
        let mut index = Self::default();
        let mut pending = Vec::<(u8, Link)>::new();
        let mut previous = None;
        while let Some((key, value)) = rows.next_element::<(K, V)>()? {
            let hash = Self::key_hash(&key).map_err(A::Error::custom)?;
            if let Some(prior) = previous {
                if hash < prior {
                    return Err(A::Error::custom("archive identities out of digest order"));
                }
                let bit = first_different_bit(&prior, &hash).ok_or_else(|| A::Error::custom("duplicate history digest"))?;
                index.close_subtrees(&mut pending, bit).map_err(A::Error::custom)?;
                pending.push((bit, index.root.take().ok_or_else(|| A::Error::custom("missing history subtree"))?));
            }
            index.root = Some(index.leaf(&key, &value).map_err(A::Error::custom)?);
            index.count = index.count.checked_add(1).ok_or_else(|| A::Error::custom("history count overflow"))?;
            previous = Some(hash);
        }
        index.close_subtrees(&mut pending, 0).map_err(A::Error::custom)?;
        Ok(index)
    }

    fn close_subtrees(&mut self, pending: &mut Vec<(u8, Link)>, minimum_bit: u8) -> Result<()> {
        while pending.last().is_some_and(|(bit, _)| *bit >= minimum_bit) {
            let (bit, left) = pending.pop().ok_or("missing history branch")?;
            let right = self.root.ok_or("missing right history subtree")?;
            self.root = Some(self.branch(bit, [left, right])?);
        }
        Ok(())
    }

    pub(crate) fn visit(&self, f: impl FnMut(&K, &V) -> Result<()>) -> Result<()> {
        let stack = self.root.into_iter().map(|link| (link, None)).collect();
        if self.visit_rows(stack, f)? != self.count {
            return Err(storage_error("incomplete history index"));
        }
        Ok(())
    }

    fn visit_rows(&self, mut stack: Vec<(Link, Option<u8>)>,
        mut f: impl FnMut(&K, &V) -> Result<()>) -> Result<usize> {
        let mut count = 0usize;
        while let Some((link, prior)) = stack.pop() {
            match self.read(link)? {
                Node::Leaf(k, v) => {
                    f(&k, &v)?;
                    count = count.checked_add(1).ok_or("history count overflow")?;
                }
                Node::Branch(bit, links) => {
                    if prior.is_some_and(|p| p >= bit) {
                        return Err(storage_error("invalid history index depth"));
                    }
                    stack.push((links[1], Some(bit)));
                    stack.push((links[0], Some(bit)));
                }
            }
        }
        Ok(count)
    }
}

// Writer-local JSON fragments in canonical digest order. Split on the
// first digest byte, bounding the directory to 256 entries. A changed
// subtree is validated and encoded once; unchanged digests reuse checked
// rows without deserializing their file-backed histories.
#[derive(Default)]
pub(crate) struct ArchiveEncoding {
    blocks: std::collections::BTreeMap<[u8; 32], (usize, std::ops::Range<usize>)>,
    image: Option<([u8; 32], usize, Arc<[u8]>)>,
}

impl ArchiveEncoding {
    pub(crate) fn encode<K: Serialize + DeserializeOwned + Eq, V: Serialize + DeserializeOwned>(
        &mut self, index: &Index<K, V>,
    ) -> Result<Arc<[u8]>> {
        let Some(root) = index.root else {
            if index.count != 0 { return Err(storage_error("missing archive root")); }
            *self = Self::default();
            return Ok(Arc::from(&b"[]"[..]));
        };
        if let Some((digest, count, bytes)) = &self.image
            && *digest == root.digest && *count == index.count {
            return Ok(Arc::clone(bytes));
        }
        let mut pending = vec![(root, None)];
        let mut next = std::collections::BTreeMap::new();
        let mut out = vec![b'['];
        let mut count = 0usize;
        while let Some((link, parent)) = pending.pop() {
            let start = out.len() + usize::from(count > 0);
            let before = count;
            if let (Some((n, span)), Some((_, _, bytes))) =
                (self.blocks.get(&link.digest), &self.image)
            {
                if count > 0 { out.push(b','); }
                out.extend_from_slice(&bytes[span.clone()]);
                count = count.checked_add(*n).ok_or("archive count overflow")?;
            } else {
                let mut row = |k: &K, v: &V| -> Result<()> {
                    if out.len() > 1 { out.push(b','); }
                    crate::finite::check(&(k, v))?;
                    serde_json::to_writer(&mut out, &(k, v)).map_err(storage_error)
                };
                let n = match index.read(link)? {
                    Node::Leaf(k, v) => { row(&k, &v)?; 1 }
                    Node::Branch(bit, children) => {
                        if parent.is_some_and(|p| p >= bit) {
                            return Err(storage_error("invalid history index depth"));
                        }
                        let pair = [(children[1], Some(bit)), (children[0], Some(bit))];
                        if bit < 8 {
                            pending.extend(pair);
                            continue;
                        }
                        index.visit_rows(pair.into(), row)?
                    }
                };
                count = count.checked_add(n).ok_or("archive count overflow")?;
            }
            next.insert(link.digest, (count-before, start..out.len()));
        }
        if count != index.count { return Err(storage_error("incomplete history index")); }
        out.push(b']');
        let bytes = Arc::<[u8]>::from(out);
        self.image = Some((root.digest, count, Arc::clone(&bytes)));
        self.blocks = next;
        Ok(bytes)
    }
}

#[test]
fn cached_archive_matches_canonical_rows_after_edits() -> Result<()> {
    let mut index = Index::<u64,u64>::default();
    let mut cache = ArchiveEncoding::default();
    for i in 0..800 { index.insert(&i, &(i+1))?; }
    for i in [0, 7, 405, 799] {
        index.replace(&i, &999)?;
        let bytes = cache.encode(&index)?;
        assert_eq!(&*bytes, serde_json::to_vec(&index).unwrap().as_slice());
        assert!(Arc::ptr_eq(&bytes, &cache.encode(&index)?));
        assert!(cache.blocks.len() <= 256);
    }
    Ok(())
}

impl<K: Serialize + DeserializeOwned + Eq, V: Serialize + DeserializeOwned> Serialize
    for Index<K, V>
{
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(self.count))?;
        self.visit(|k, v| seq.serialize_element(&(k, v)).map_err(|e| e.to_string()))
            .map_err(serde::ser::Error::custom)?;
        seq.end()
    }
}
impl<'de, K: Serialize + DeserializeOwned + Eq, V: Serialize + DeserializeOwned> Deserialize<'de>
    for Index<K, V>
{
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Rows<K, V>(PhantomData<(K, V)>);
        impl<'de, K: Serialize + DeserializeOwned + Eq, V: Serialize + DeserializeOwned>
            Visitor<'de> for Rows<K, V>
        {
            type Value = Index<K, V>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("distinct archived identities")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> std::result::Result<Self::Value, A::Error> {
                Index::restore_rows(seq)
            }
        }
        d.deserialize_seq(Rows(PhantomData))
    }
}

/// Unresolved annotations only. Ordinary bursts stay in RAM. Overflow
/// shares the immutable file backing and ledger codec of the ledger.
/// A settled ID releases its slot, never an arbitrary older observation.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, bound(serialize = "V: Serialize + DeserializeOwned", deserialize = "V: Serialize + DeserializeOwned"))]
pub struct PendingTrades<V> {
    hot: std::collections::BTreeMap<u64, V>,
    overflow: Index<u64, V>,
    draining: Index<u64, V>,
    appended: usize,
}

impl<V> Default for PendingTrades<V> {
    fn default() -> Self {
        Self { hot: Default::default(), overflow: Index::default(), draining: Index::default(), appended: 0 }
    }
}

impl<V: Copy + Serialize + DeserializeOwned> PendingTrades<V> {
    pub fn spilled(&self) -> usize { self.overflow.len() + self.draining.len() }
    pub fn len(&self) -> usize { self.hot.len() + self.spilled() }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn get(&self, id: u64) -> Result<Option<V>> {
        if let Some(value) = self.hot.get(&id) { return Ok(Some(*value)); }
        if let Some(value) = self.overflow.get(&id)? { return Ok(Some(value)); }
        self.draining.get(&id)
    }

    // Each cold insertion pays for at most one migration. A single
    // unresolved trade must not pin the paths of every later correction.
    // Mutate cloned roots so an I/O error cannot strand a moved identity.
    fn spill(&mut self, id: u64, value: V) -> Result<()> {
        if self.draining.is_empty() && self.appended >= self.overflow.len().saturating_mul(2).max(128) {
            self.draining = std::mem::take(&mut self.overflow);
            self.appended = 0;
        }
        let mut current = self.overflow.clone();
        let mut old = self.draining.clone();
        let moved = old.remove_leaf(None)?;
        if let Some((key, pending)) = moved {
            current.insert(&key, &pending)?;
        }
        current.insert(&id, &value)?;
        self.appended = self.appended.saturating_add(1 + usize::from(moved.is_some()));
        self.overflow = current;
        self.draining = old;
        Ok(())
    }

    pub fn insert(&mut self, id: u64, value: V, budget: u32) -> Result<()> {
        use crate::control::inventory::tree_bytes;
        if self.get(id)?.is_some() { return Ok(()); }
        let budget = u64::from(budget);
        if tree_bytes::<u64, V>(self.hot.len() + 1) <= budget {
            self.hot.insert(id, value);
            return Ok(());
        }
        // Converge to a reduced budget without a whole-map pause.
        if tree_bytes::<u64, V>(self.hot.len()) > budget
            && let Some((&key, &pending)) = self.hot.first_key_value()
        {
            self.spill(key, pending)?;
            self.hot.remove(&key);
        }
        self.spill(id, value)
    }

    pub fn remove(&mut self, id: u64) -> Result<Option<V>> {
        if let Some(value) = self.hot.remove(&id) { return Ok(Some(value)); }
        if let Some((_, value)) = self.overflow.remove_leaf(Some(&id))? {
            if self.overflow.is_empty() { self.appended = 0; }
            return Ok(Some(value));
        }
        Ok(self.draining.remove_leaf(Some(&id))?.map(|(_, value)| value))
    }

    pub fn visit(&self, mut visit: impl FnMut(u64, V) -> Result<()>) -> Result<()> {
        for (&id, &value) in &self.hot { visit(id, value)?; }
        self.overflow.visit(|&id, &value| visit(id, value))?;
        self.draining.visit(|&id, &value| visit(id, value))
    }
}
