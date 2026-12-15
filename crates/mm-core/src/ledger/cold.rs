//! Immutable, file-backed Patricia index over digests of full identities.
//! Each state clone owns a root. Appends copy only the search path. A
//! checkpoint carries reachable leaves, never process-local offsets.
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
    pub(crate) fn adopt_if_unchanged(&mut self, compact: Self) {
        if *self == compact { *self = compact; }
    }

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

    /// Rebase a compact index onto a newer immutable root. Keys are only
    /// inserted or replaced. A new split above an old subtree routes the
    /// entire old subtree to one side, determined by any of its keys.
    /// Postorder traversal uses at most one pending sibling per digest bit.
    pub(crate) fn catch_up(&mut self, latest: &Self) -> Result<()> {
        if self == latest { return Ok(()); }
        let root = latest.root.ok_or("history root disappeared")?;
        enum Step {
            Visit(Link, Option<Link>, Option<u8>),
            Join(u8),
        }
        let mut pending = vec![Step::Visit(root, self.root, None)];
        let mut ready = Vec::new();
        while let Some(step) = pending.pop() {
            let child = match step {
                Step::Join(bit) => {
                    let right = ready.pop().ok_or("missing right history child")?;
                    let left = ready.pop().ok_or("missing left history child")?;
                    self.branch(bit, [left, right])?
                }
                Step::Visit(new, Some(old), _) if new.digest == old.digest => old,
                Step::Visit(new, old, parent) => match latest.read(new)? {
                    Node::Leaf(key, value) => self.leaf(&key, &value)?,
                    Node::Branch(bit, children) => {
                        if parent.is_some_and(|p| p >= bit) {
                            return Err(storage_error("invalid history index depth"));
                        }
                        let mut prior = [None; 2];
                        if let Some(old) = old {
                            let mut cursor = old;
                            let mut previous = parent;
                            loop {
                                match self.read(cursor)? {
                                    Node::Branch(b, pair) if b == bit && cursor.offset == old.offset => {
                                        prior = pair.map(Some);
                                        break;
                                    }
                                    Node::Branch(b, pair) if b > bit && previous.is_none_or(|p| b > p) => {
                                        previous = Some(b);
                                        cursor = pair[0];
                                    }
                                    Node::Branch(..) => return Err(storage_error("invalid history split")),
                                    Node::Leaf(key, _) => {
                                        prior[direction(&Self::key_hash(&key)?, bit)] = Some(old);
                                        break;
                                    }
                                }
                            }
                        }
                        pending.push(Step::Join(bit));
                        for side in [1, 0] {
                            pending.push(Step::Visit(children[side], prior[side], Some(bit)));
                        }
                        continue;
                    }
                },
            };
            ready.push(child);
        }
        if ready.len() != 1 || ready[0].digest != root.digest {
            return Err(storage_error("rebased history root mismatch"));
        }
        self.root = ready.pop();
        self.count = latest.count;
        Ok(())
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
    fn remove(&mut self, key: &K) -> Result<Option<V>> {
        let Some(mut cursor) = self.root else { return Ok(None) };
        let hash = Self::key_hash(key)?;
        let mut path = Vec::new();
        let value = loop {
            match self.read(cursor)? {
                Node::Leaf(old, value) if old == *key => break value,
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

    /// Checkpoints visit leaves in digest order. Each completed subtree is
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

    pub(crate) fn visit(&self, mut f: impl FnMut(&K, &V) -> Result<()>) -> Result<()> {
        let mut stack = Vec::new();
        if let Some(root) = self.root {
            stack.push((root, None));
        }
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
        if count != self.count {
            return Err(storage_error("incomplete history index"));
        }
        Ok(())
    }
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
/// shares the immutable file backing and checkpoint codec of the ledger.
/// A settled ID releases its slot, never an arbitrary older observation.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, bound(serialize = "V: Serialize + DeserializeOwned", deserialize = "V: Serialize + DeserializeOwned"))]
pub struct PendingTrades<V> {
    hot: std::collections::BTreeMap<u64, V>,
    overflow: Index<u64, V>,
}

impl<V> Default for PendingTrades<V> {
    fn default() -> Self {
        Self { hot: Default::default(), overflow: Index::default() }
    }
}

impl<V: Copy + Serialize + DeserializeOwned> PendingTrades<V> {
    pub fn len(&self) -> usize { self.hot.len() + self.overflow.len() }
    pub fn is_empty(&self) -> bool { self.hot.is_empty() && self.overflow.is_empty() }
    pub fn get(&self, id: u64) -> Result<Option<V>> {
        match self.hot.get(&id) {
            Some(v) => Ok(Some(*v)),
            None => self.overflow.get(&id),
        }
    }

    pub fn insert(&mut self, id: u64, value: V, budget: u32) -> Result<()> {
        if self.get(id)?.is_some() { return Ok(()); }
        // Same B-tree envelope as solver admission, with space for the
        // node a split can add. Existing records keep their original cut.
        let next = crate::control::inventory::tree_bytes::<u64, V>(self.hot.len() + 1);
        if next <= u64::from(budget) {
            self.hot.insert(id, value);
            Ok(())
        } else {
            self.overflow.insert(&id, &value)
        }
    }

    pub fn remove(&mut self, id: u64) -> Result<Option<V>> {
        match self.hot.remove(&id) {
            Some(v) => Ok(Some(v)),
            None => self.overflow.remove(&id),
        }
    }

    pub fn visit(&self, mut visit: impl FnMut(u64, V) -> Result<()>) -> Result<()> {
        for (&id, &value) in &self.hot { visit(id, value)?; }
        self.overflow.visit(|&id, &value| visit(id, value))
    }
}
