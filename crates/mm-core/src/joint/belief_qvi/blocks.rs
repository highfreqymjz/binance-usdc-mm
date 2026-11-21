//! Persistent blocks produced by sparse row accumulation. Traversal borrows
//! the conditional cells directly, including their covariance and PGF.
use super::JointBranch;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JointBelief {
    // QVI cuts and replay snapshots share the conditional cells until a
    // branch changes. Arc serializes as the same nested sequence as Vec.
    blocks: Arc<Vec<Vec<JointBranch>>>,
}
impl JointBelief {
    pub(super) fn from_blocks(blocks: Vec<Vec<JointBranch>>) -> Self {
        Self { blocks: Arc::new(blocks) }
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &JointBranch> {
        self.blocks.iter().flatten()
    }
    pub fn iter_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut JointBranch> {
        Arc::make_mut(&mut self.blocks).iter_mut().flatten()
    }
    pub fn len(&self) -> usize {
        self.blocks.iter().map(Vec::len).sum()
    }
    pub fn is_empty(&self) -> bool {
        self.blocks.iter().all(Vec::is_empty)
    }
    pub fn first(&self) -> Option<&JointBranch> {
        self.iter().next()
    }

    pub(in crate::joint) fn reset_accrued_wealth(&mut self) {
        use crate::joint::qvi::cell_enclosure::Interval;
        if self.iter().any(|branch| {
            branch.accrued_wealth.to_bits() != 0
                || branch.wealth_is_mean
                || branch.accrued_wealth_bounds != Interval::point(0.0)
        }) {
            for branch in self {
                branch.reset_accrued_wealth();
            }
        }
    }
}
impl From<Vec<JointBranch>> for JointBelief {
    fn from(cells: Vec<JointBranch>) -> Self {
        Self::from_blocks(if cells.is_empty() { Vec::new() } else { vec![cells] })
    }
}
impl<'a> IntoIterator for &'a JointBelief {
    type Item = &'a JointBranch;
    type IntoIter = std::iter::Flatten<std::slice::Iter<'a, Vec<JointBranch>>>;
    fn into_iter(self) -> Self::IntoIter {
        self.blocks.iter().flatten()
    }
}
impl<'a> IntoIterator for &'a mut JointBelief {
    type Item = &'a mut JointBranch;
    type IntoIter = std::iter::Flatten<std::slice::IterMut<'a, Vec<JointBranch>>>;
    fn into_iter(self) -> Self::IntoIter {
        Arc::make_mut(&mut self.blocks).iter_mut().flatten()
    }
}
impl IntoIterator for JointBelief {
    type Item = JointBranch;
    type IntoIter = std::iter::Flatten<std::vec::IntoIter<Vec<JointBranch>>>;
    fn into_iter(self) -> Self::IntoIter {
        Arc::unwrap_or_clone(self.blocks).into_iter().flatten()
    }
}
impl std::ops::Index<usize> for JointBelief {
    type Output = JointBranch;
    fn index(&self, i: usize) -> &JointBranch {
        self.iter().nth(i).expect("posterior cell index")
    }
}
impl std::ops::IndexMut<usize> for JointBelief {
    fn index_mut(&mut self, i: usize) -> &mut JointBranch {
        self.iter_mut().nth(i).expect("posterior cell index")
    }
}
