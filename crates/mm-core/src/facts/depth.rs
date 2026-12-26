//! One persistent AVL tree per side. Only immutable price/size pairs
//! cross the serialization boundary. Rank, height and volume are derived.
use std::{cmp::Ordering, sync::Arc};

type Link = Option<Arc<Node>>;

#[derive(Clone, Debug)]
struct Node {
    price: i64,
    size: i64,
    left: Link,
    right: Link,
    count: usize,
    height: u8,
    volume: i128,
}

fn height(link: &Link) -> u8 {
    link.as_ref().map_or(0, |n| n.height)
}
fn count(link: &Link) -> usize {
    link.as_ref().map_or(0, |n| n.count)
}
fn volume(link: &Link) -> i128 {
    link.as_ref().map_or(0, |n| n.volume)
}

impl Node {
    fn refresh(&mut self) {
        self.height = 1 + height(&self.left).max(height(&self.right));
        self.count = count(&self.left) + 1 + count(&self.right);
        // At most usize::MAX distinct i64 quantities fit in this tree.
        self.volume = volume(&self.left) + i128::from(self.size) + volume(&self.right);
    }
    fn children(&self, descending: bool) -> (&Link, &Link) {
        if descending {
            (&self.right, &self.left)
        } else {
            (&self.left, &self.right)
        }
    }
}

fn rotate(root: &mut Link, left: bool) {
    let mut old = root.take().expect("rotation root");
    let parent = Arc::make_mut(&mut old);
    let mut up = if left {
        parent.right.take()
    } else {
        parent.left.take()
    }
    .expect("rotation child");
    let child = Arc::make_mut(&mut up);
    if left {
        parent.right = child.left.take();
        parent.refresh();
        child.left = Some(old);
    } else {
        parent.left = child.right.take();
        parent.refresh();
        child.right = Some(old);
    }
    child.refresh();
    *root = Some(up);
}

fn balance(root: &mut Link) {
    let Some(root_arc) = root else { return };
    let n = Arc::make_mut(root_arc);
    let skew = i16::from(height(&n.left)) - i16::from(height(&n.right));
    if skew > 1 {
        let l = n.left.as_ref().expect("left heavy");
        if height(&l.left) < height(&l.right) {
            rotate(&mut n.left, true);
        }
        rotate(root, false);
    } else if skew < -1 {
        let r = n.right.as_ref().expect("right heavy");
        if height(&r.right) < height(&r.left) {
            rotate(&mut n.right, false);
        }
        rotate(root, true);
    } else {
        n.refresh();
    }
}

fn pop_min(root: &mut Link) -> (i64, i64) {
    let n = Arc::make_mut(root.as_mut().expect("nonempty successor tree"));
    if n.left.is_none() {
        let value = (n.price, n.size);
        *root = n.right.take();
        return value;
    }
    let value = pop_min(&mut n.left);
    balance(root);
    value
}

fn update(root: &mut Link, price: i64, size: Option<i64>) -> Option<i64> {
    let Some(arc) = root else {
        if let Some(size) = size {
            *root = Some(Arc::new(Node {
                price,
                size,
                left: None,
                right: None,
                count: 1,
                height: 1,
                volume: i128::from(size),
            }));
        }
        return None;
    };
    // Descend once. Shared ancestors are copied only on the way back
    // from a real edit. A redundant absolute update keeps both roots.
    let old = match price.cmp(&arc.price) {
        Ordering::Equal => {
            let old = arc.size;
            if size == Some(old) { return Some(old); }
            if let Some(value) = size {
                Arc::make_mut(arc).size = value;
            } else if arc.left.is_none() || arc.right.is_none() {
                *root = arc.left.as_ref().or(arc.right.as_ref()).cloned();
                return Some(old);
            } else {
                let n = Arc::make_mut(arc);
                (n.price, n.size) = pop_min(&mut n.right);
            }
            Some(old)
        }
        direction => {
            let right = direction == Ordering::Greater;
            let old = if let Some(n) = Arc::get_mut(arc) {
                update(if right { &mut n.right } else { &mut n.left }, price, size)
            } else {
                let mut branch = arc.children(right).0.clone();
                let prior = update(&mut branch, price, size);
                if prior == size { return prior; }
                let n = Arc::make_mut(arc);
                if right { n.right = branch; } else { n.left = branch; }
                prior
            };
            if old == size { return old; }
            old
        }
    };
    balance(root);
    old
}

#[derive(Debug, Clone, Default)]
pub(super) struct Tree(Link);
impl PartialEq for Tree {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other) || (self.len() == other.len() && self.iter().eq(other.iter()))
    }
}
impl Eq for Tree {}

impl Tree {
    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    pub(super) fn len(&self) -> usize {
        count(&self.0)
    }
    pub(super) fn get(&self, price: &i64) -> Option<&i64> {
        let mut node = self.0.as_deref()?;
        loop {
            node = match price.cmp(&node.price) {
                Ordering::Less => node.left.as_deref()?,
                Ordering::Greater => node.right.as_deref()?,
                Ordering::Equal => return Some(&node.size),
            };
        }
    }
    pub(super) fn insert(&mut self, price: i64, size: i64) -> Option<i64> {
        update(&mut self.0, price, Some(size))
    }
    pub(super) fn remove(&mut self, price: &i64) -> Option<i64> {
        update(&mut self.0, *price, None)
    }
    pub(super) fn edge(&self, descending: bool) -> Option<(&i64, &i64)> {
        let mut node = self.0.as_deref()?;
        while let Some(next) = node.children(descending).0.as_deref() {
            node = next;
        }
        Some((&node.price, &node.size))
    }
    pub(super) fn iter(&self) -> Iter<'_> {
        Iter {
            front: Path::new(&self.0),
            back: Path::new(&self.0),
            left: self.len(),
        }
    }
}

// Independent cursors share a remaining count so mixed-direction traversal
// cannot cross. No allocation on creation, including for the unused end.
struct Path<'a> {
    next: Option<&'a Node>,
    stack: Vec<&'a Node>,
}
impl<'a> Path<'a> {
    fn new(root: &'a Link) -> Self {
        Self {
            next: root.as_deref(),
            stack: Vec::new(),
        }
    }
    fn step(&mut self, descending: bool) -> Option<(&'a i64, &'a i64)> {
        if let Some(root) = self.next.take() {
            self.stack.reserve(usize::from(root.height));
            let mut n = root;
            while let Some(child) = n.children(descending).0.as_deref() {
                self.stack.push(n);
                n = child;
            }
            self.next = n.children(descending).1.as_deref();
            return Some((&n.price, &n.size));
        }
        let n = self.stack.pop()?;
        self.next = n.children(descending).1.as_deref();
        Some((&n.price, &n.size))
    }
}
pub struct Iter<'a> {
    front: Path<'a>,
    back: Path<'a>,
    left: usize,
}
impl<'a> Iterator for Iter<'a> {
    type Item = (&'a i64, &'a i64);
    fn next(&mut self) -> Option<Self::Item> {
        self.left = self.left.checked_sub(1)?;
        self.front.step(false)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}
impl DoubleEndedIterator for Iter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.left = self.left.checked_sub(1)?;
        self.back.step(true)
    }
}
impl ExactSizeIterator for Iter<'_> {}
impl std::iter::FusedIterator for Iter<'_> {}

impl super::Levels {
    /// One-based position where a missing price would enter the ladder.
    /// Used only to invalidate dependent external prefixes.
    pub(crate) fn insertion_rank(&self, price: i64, descending: bool) -> usize {
        let mut node = self.map.0.as_deref();
        let mut rank = 1;
        while let Some(n) = node {
            let (first, last) = n.children(descending);
            if price == n.price { return rank + count(first); }
            if (price > n.price) == descending { node = first.as_deref(); }
            else { rank += 1 + count(first); node = last.as_deref(); }
        }
        rank
    }
    /// One-based raw rank and displayed quantity at a particular price.
    pub(crate) fn rank(&self, price: i64, descending: bool) -> Option<(usize, i64)> {
        let mut node = self.map.0.as_deref()?;
        let mut before = 0;
        loop {
            let (first, last) = node.children(descending);
            if price == node.price {
                return Some((before + count(first) + 1, node.size));
            }
            if (price > node.price) == descending {
                node = first.as_deref()?;
            } else {
                before += count(first) + 1;
                node = last.as_deref()?;
            }
        }
    }
    /// First occupied price reaching an inclusive quantity in touch order.
    /// An empty book or a request past the last covered lot has no answer.
    pub(crate) fn price_at_volume(&self, mut atoms: i128, descending: bool) -> Option<i64> {
        if atoms <= 0 { return None; }
        let mut node = self.map.0.as_deref()?;
        loop {
            let (first, last) = node.children(descending);
            let ahead = volume(first);
            if atoms <= ahead {
                node = first.as_deref()?;
            } else {
                atoms -= ahead;
                if atoms <= i128::from(node.size) { return Some(node.price); }
                atoms -= i128::from(node.size);
                node = last.as_deref()?;
            }
        }
    }

    /// Boundary price and inclusive quantity at raw rank k, in touch order.
    pub(crate) fn prefix(&self, mut k: usize, descending: bool) -> Option<(i64, i128)> {
        if k == 0 || k > self.len() {
            return None;
        }
        let mut node = self.map.0.as_deref()?;
        let mut total = 0;
        loop {
            let (first, last) = node.children(descending);
            let here = count(first) + 1;
            if k < here {
                node = first.as_deref()?;
            } else {
                total += volume(first) + i128::from(node.size);
                if k == here {
                    return Some((node.price, total));
                }
                k -= here;
                node = last.as_deref()?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn depth_rank_prefix_and_history_survive_rotations() {
        let mut tree = super::super::Levels::new();
        let mut ordered = std::collections::BTreeMap::new();
        for i in 1..=127 {
            let p = (i * 37) % 127 + 1;
            tree.insert(p, i);
            ordered.insert(p, i);
        }
        let frozen = tree.clone();
        for p in (1..128).step_by(3) {
            assert_eq!(tree.remove(&p), ordered.remove(&p));
        }
        for p in (2..128).step_by(5) {
            assert_eq!(tree.insert(p, p * 2), ordered.insert(p, p * 2));
        }
        assert_eq!(frozen.len(), 127);
        assert_eq!(frozen.prefix(127, true), Some((1, 8128)));
        for desc in [false, true] {
            let mut rows: Vec<_> = ordered.iter().collect();
            if desc { rows.reverse(); }
            let mut total = 0i128;
            for (i, (&p, &q)) in rows.into_iter().enumerate() {
                assert_eq!(tree.price_at_volume(total + 1, desc), Some(p));
                total += i128::from(q);
                assert_eq!(tree.price_at_volume(total, desc), Some(p));
                assert_eq!(tree.rank(p, desc), Some((i + 1, q)));
                assert_eq!(tree.prefix(i + 1, desc), Some((p, total)));
            }
            assert_eq!(tree.price_at_volume(0, desc), None);
            assert_eq!(tree.price_at_volume(total + 1, desc), None);
            assert_eq!(tree.prefix(ordered.len()+1, desc), None);
        }
    }
}
