//! Immutable, file-backed Patricia index over digests of full identities.
//! Each state clone owns a root. Appends copy only the search path. A
//! ledger carries reachable leaves, never process-local offsets: a base
//! carries them all as one object keyed by identity, a delta carries the
//! leaves that differ from the root it was last written at (`changes`).
use crate::{
    Result,
    history_file::{Segment, storage_error},
};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, MapAccess, Visitor},
    ser::SerializeMap,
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

    /// Build from distinct identities in digest order. Each completed
    /// subtree is written once. Only the path to the rightmost leaf remains
    /// unfinished.
    fn restore_rows(rows: Vec<([u8; 32], K, V)>) -> Result<Self> {
        let mut index = Self::default();
        let mut pending = Vec::<(u8, Link)>::new();
        let mut previous = None;
        for (hash, key, value) in rows {
            if let Some(prior) = previous {
                let bit = first_different_bit(&prior, &hash).ok_or("duplicate archived identity")?;
                index.close_subtrees(&mut pending, bit)?;
                pending.push((bit, index.root.take().ok_or("missing history subtree")?));
            }
            index.root = Some(index.leaf(&key, &value)?);
            index.count = index.count.checked_add(1).ok_or("history count overflow")?;
            previous = Some(hash);
        }
        index.close_subtrees(&mut pending, 0)?;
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

    /// Every leaf below `link`, left to right.
    fn leaves(&self, link: Link, f: &mut dyn FnMut(K, V) -> Result<()>) -> Result<()> {
        let mut stack = vec![(link, None)];
        while let Some((link, prior)) = stack.pop() {
            match self.read(link)? {
                Node::Leaf(k, v) => f(k, v)?,
                Node::Branch(bit, links) => {
                    if prior.is_some_and(|p| p >= bit) {
                        return Err(storage_error("invalid history index depth"));
                    }
                    stack.push((links[1], Some(bit)));
                    stack.push((links[0], Some(bit)));
                }
            }
        }
        Ok(())
    }

    /// Digest of one identity below `link`.
    fn member_hash(&self, mut link: Link) -> Result<[u8; 32]> {
        let mut prior = None;
        loop {
            match self.read(link)? {
                Node::Leaf(k, _) => return Self::key_hash(&k),
                Node::Branch(bit, links) => {
                    if prior.is_some_and(|p| p >= bit) {
                        return Err(storage_error("invalid history index depth"));
                    }
                    prior = Some(bit);
                    link = links[0];
                }
            }
        }
    }

    /// What turns the identities of `old` into those of `self`: each
    /// identity whose value is new or different with its value, each one
    /// that is gone with `None`, each identity at most once.
    ///
    /// A node's digest covers everything below it, so two subtrees with one
    /// digest hold the same leaves and are not read: the cost is the paths
    /// to the leaves that differ, not the size of either index. The
    /// identities below a branch agree on every digest bit before its bit.
    /// Two branches on the same bit therefore split both sets alike; where
    /// one side branches earlier than the other, the other's identities all
    /// lie on one side of that branch, the side any one of them names.
    pub(crate) fn changes(&self, old: &Self, change: &mut dyn FnMut(&K, Option<&V>) -> Result<()>) -> Result<()> {
        self.subtree_changes(old, old.root, self.root, change)
    }

    fn subtree_changes(
        &self, old: &Self, before: Option<Link>, after: Option<Link>,
        change: &mut dyn FnMut(&K, Option<&V>) -> Result<()>,
    ) -> Result<()> {
        let (before, after) = match (before, after) {
            (None, None) => return Ok(()),
            (None, Some(after)) => return self.leaves(after, &mut |k, v| change(&k, Some(&v))),
            (Some(before), None) => return old.leaves(before, &mut |k, _| change(&k, None)),
            (Some(before), Some(after)) if before.digest == after.digest => return Ok(()),
            (Some(before), Some(after)) => (before, after),
        };
        match (old.read(before)?, self.read(after)?) {
            (Node::Leaf(gone, _), Node::Leaf(k, v)) => {
                if gone != k {
                    change(&gone, None)?;
                }
                change(&k, Some(&v))
            }
            (Node::Branch(left, olds), Node::Branch(right, news)) if left == right => {
                self.subtree_changes(old, Some(olds[0]), Some(news[0]), change)?;
                self.subtree_changes(old, Some(olds[1]), Some(news[1]), change)
            }
            (Node::Branch(left, olds), Node::Branch(right, _)) if left < right => {
                let side = direction(&self.member_hash(after)?, left);
                self.subtree_changes(old, Some(olds[side]), Some(after), change)?;
                old.leaves(olds[1 - side], &mut |k, _| change(&k, None))
            }
            (Node::Branch(bit, olds), Node::Leaf(k, _)) => {
                let side = direction(&Self::key_hash(&k)?, bit);
                self.subtree_changes(old, Some(olds[side]), Some(after), change)?;
                old.leaves(olds[1 - side], &mut |k, _| change(&k, None))
            }
            (_, Node::Branch(bit, news)) => {
                let side = direction(&old.member_hash(before)?, bit);
                self.subtree_changes(old, Some(before), Some(news[side]), change)?;
                self.leaves(news[1 - side], &mut |k, v| change(&k, Some(&v)))
            }
        }
    }
}

impl<K: Serialize + DeserializeOwned + Eq, V: Serialize + DeserializeOwned> Serialize
    for Index<K, V>
{
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.count))?;
        self.visit(|k, v| map.serialize_entry(k, v).map_err(|e| e.to_string()))
            .map_err(serde::ser::Error::custom)?;
        map.end()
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
            // A ledger lists the identities in the order they were written:
            // base leaves first, then each delta's. The index is built from
            // their digest order, which the writer's order does not affect.
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
                use serde::de::Error;
                let mut rows = Vec::new();
                while let Some((key, value)) = map.next_entry::<K, V>()? {
                    rows.push((Index::<K, V>::key_hash(&key).map_err(A::Error::custom)?, key, value));
                }
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                Index::restore_rows(rows).map_err(A::Error::custom)
            }
        }
        d.deserialize_map(Rows(PhantomData))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn changes_turn_the_old_identities_into_the_new() {
        let mut index = Index::<u64, u64>::default();
        let mut model = BTreeMap::new();
        let mut cuts = vec![(index.clone(), model.clone())];
        for step in 0..600u64 {
            let key = step * 7919 % 257;
            if !model.contains_key(&key) {
                index.insert(&key, &step).unwrap();
                model.insert(key, step);
            } else if step % 3 == 0 {
                assert!(index.remove_leaf(Some(&key)).unwrap().is_some());
                model.remove(&key);
            } else {
                index.replace(&key, &step).unwrap();
                model.insert(key, step);
            }
            if step % 13 == 0 {
                cuts.push((index.clone(), model.clone()));
            }
        }
        cuts.push((index, model));
        for (old, before) in &cuts {
            for (new, after) in &cuts {
                let mut rebuilt = before.clone();
                let mut named = BTreeSet::new();
                new.changes(old, &mut |key, value| {
                    assert!(named.insert(*key));
                    match value {
                        Some(value) => assert_ne!(rebuilt.insert(*key, *value), Some(*value)),
                        None => assert!(rebuilt.remove(key).is_some()),
                    }
                    Ok(())
                }).unwrap();
                assert_eq!(&rebuilt, after);
                // Through the ledger: an object of identities in any order.
                let text = serde_json::to_string(new).unwrap();
                let read: Index<u64, u64> = serde_json::from_str(&text).unwrap();
                assert!(read == *new);
            }
        }
    }
}
