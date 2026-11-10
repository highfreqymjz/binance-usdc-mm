//! Continuation-value sparse cache for Q2.
//! Avoids re-solving the full continuous-value grid on every controller review.
//! Each entry is keyed by (artifact hash, information-state coordinate quantile,
//! physical time) and stores the last computed decision value plus its operator
//! error contribution. Cache hits short-circuit `ValueFunction::decide`; misses
//! recompute and insert. Entries are evicted when the artifact version changes
//! or the state leaves the declared value support — never interpolated outside
//! support (no extrapolation).
use crate::Result;
use crate::joint::qvi::{self, State};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One cached continuation decision at an information-state/time cell.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub time: f64,
    /// Quantized information-state coordinates (one key per axis).
    pub coordinates: Vec<i64>,
    pub choice: qvi::Choice,
    pub value: f64,
    pub continuation_value: f64,
    /// Operator error contribution for this cell, from `ValueFunction::decide`.
    pub operator_error_money: f64,
    pub next_review: f64,
}

/// Sparse continuation-value cache. Bounded by `maximum_entries`; oldest entries
/// are evicted first (FIFO) to keep memory predictable.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ValueCache {
    entries: BTreeMap<String, CacheEntry>,
    order: Vec<String>,
    maximum_entries: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}
impl ValueCache {
    pub fn new(maximum_entries: usize) -> Result<Self> {
        if maximum_entries == 0 {
            return Err("value cache must have at least one entry".into());
        }
        Ok(Self {
            entries: BTreeMap::new(),
            order: Vec::new(),
            maximum_entries,
            hits: 0,
            misses: 0,
            evictions: 0,
        })
    }
    fn cache_key(artifact_hash: &str, time: f64, coordinates: &[i64]) -> String {
        let mut k = artifact_hash.to_owned();
        k.push('|');
        k.push_str(&time.to_bits().to_string());
        k.push('|');
        k.push_str(
            &coordinates
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(","),
        );
        k
    }
    /// Quantize a continuous state coordinate to an integer axis cell.
    fn quantize(axes: &[Vec<f64>], state: &State) -> Result<Vec<i64>> {
        if axes.len() != state.coordinates.len() {
            return Err("cache quantization dimension mismatch".into());
        }
        let mut cells = Vec::with_capacity(axes.len());
        for (axis, x) in axes.iter().zip(&state.coordinates) {
            if !x.is_finite() {
                return Err("cache key coordinate not finite".into());
            }
            let cell = match axis.binary_search_by(|v| v.partial_cmp(x).unwrap()) {
                Ok(i) => i as i64,
                Err(i) => {
                    if i == 0 || i >= axis.len() {
                        // Outside support: do not cache/extrapolate.
                        return Err("state outside cache support".into());
                    }
                    let lo = axis[i - 1];
                    let hi = axis[i];
                    let t = (x - lo) / (hi - lo);
                    if t < 0.5 { (i - 1) as i64 } else { i as i64 }
                }
            };
            cells.push(cell);
        }
        Ok(cells)
    }
    pub fn lookup(
        &mut self,
        artifact_hash: &str,
        time: f64,
        domain: &qvi::Domain,
        state: &State,
    ) -> Result<Option<CacheEntry>> {
        let coordinates = Self::quantize(&domain.axes, state)?;
        let key = Self::cache_key(artifact_hash, time, &coordinates);
        if let Some(entry) = self.entries.get(&key) {
            self.hits += 1;
            return Ok(Some(entry.clone()));
        }
        self.misses += 1;
        Ok(None)
    }
    pub fn insert(
        &mut self,
        artifact_hash: &str,
        time: f64,
        domain: &qvi::Domain,
        state: &State,
        entry: CacheEntry,
    ) -> Result<()> {
        let coordinates = Self::quantize(&domain.axes, state)?;
        let key = Self::cache_key(artifact_hash, time, &coordinates);
        if self.entries.len() >= self.maximum_entries
            && !self.entries.contains_key(&key)
            && let Some(oldest) = self.order.first().cloned()
        {
            self.entries.remove(&oldest);
            self.order.remove(0);
            self.evictions += 1;
        }
        self.entries.insert(key.clone(), entry);
        self.order.push(key);
        Ok(())
    }
    /// Drop all entries when the artifact/model version changes.
    pub fn invalidate_version(&mut self, artifact_hash: &str) {
        let keys: Vec<_> = self
            .entries
            .keys()
            .filter(|k| k.starts_with(artifact_hash))
            .cloned()
            .collect();
        for key in keys {
            self.entries.remove(&key);
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
            self.evictions += 1;
        }
    }
    pub fn stats(&self) -> CacheStats {
        CacheEntryStats {
            entries: self.entries.len(),
            maximum_entries: self.maximum_entries,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntryStats {
    pub entries: usize,
    pub maximum_entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}
pub type CacheStats = CacheEntryStats;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joint::qvi::Choice;

    fn axis() -> Vec<f64> {
        vec![0.0, 0.25, 0.5, 0.75, 1.0]
    }
    fn domain() -> qvi::Domain {
        qvi::Domain {
            axes: vec![axis(), axis()],
            modes: 1,
            simplex_prefix: 0,
            maximum_nodes: 25,
        }
    }
    fn state(x: f64, y: f64) -> State {
        State {
            mode: 0,
            coordinates: vec![x, y],
        }
    }

    #[test]
    fn lookup_insert_roundtrip() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        let entry = CacheEntry {
            time: 0.0,
            coordinates: vec![2, 2],
            choice: Choice::Wait("keep".to_owned()),
            value: 1.5,
            continuation_value: 1.5,
            operator_error_money: 0.01,
            next_review: 0.01,
        };
        cache
            .insert("hash", 0.0, &domain, &state(0.5, 0.5), entry.clone())
            .unwrap();
        let hit = cache
            .lookup("hash", 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 1.5);
    }

    #[test]
    fn outside_support_not_cached() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        // x = 2.0 is outside [0,1] support.
        let result = cache.insert(
            "hash",
            0.0,
            &domain,
            &state(2.0, 0.5),
            CacheEntry {
                time: 0.0,
                coordinates: vec![0, 0],
                choice: Choice::Wait("keep".to_owned()),
                value: 0.0,
                continuation_value: 0.0,
                operator_error_money: 0.0,
                next_review: 0.0,
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn version_invalidate() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        cache
            .insert(
                "hash-a",
                0.0,
                &domain,
                &state(0.5, 0.5),
                CacheEntry {
                    time: 0.0,
                    coordinates: vec![2, 2],
                    choice: Choice::Wait("keep".to_owned()),
                    value: 1.0,
                    continuation_value: 1.0,
                    operator_error_money: 0.0,
                    next_review: 0.0,
                },
            )
            .unwrap();
        cache
            .insert(
                "hash-b",
                0.0,
                &domain,
                &state(0.5, 0.5),
                CacheEntry {
                    time: 0.0,
                    coordinates: vec![2, 2],
                    choice: Choice::Wait("keep".to_owned()),
                    value: 2.0,
                    continuation_value: 2.0,
                    operator_error_money: 0.0,
                    next_review: 0.0,
                },
            )
            .unwrap();
        cache.invalidate_version("hash-a");
        let hit = cache
            .lookup("hash-a", 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_none());
        let hit = cache
            .lookup("hash-b", 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 2.0);
    }
}
