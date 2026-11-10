//! Continuation-value sparse cache for Q2.
//! Avoids re-solving the full continuous-value grid on every controller review.
//! Each entry is keyed by (artifact hash, control mode, quantized information-state
//! coordinate, physical time) and stores the last computed decision value plus its
//! operator error contribution. Cache hits short-circuit `ValueFunction::decide`;
//! misses recompute and insert.
//!
//! Cache pollution detection: the cache remembers which artifact hash populated its
//! entries. A lookup or insert arriving under a different artifact hash invalidates
//! the entire cache — a changed artifact means previously cached decisions are no
//! longer trustworthy. The cache is discardable acceleration state, not trust
//! permission: cold start, hot cache, and disabled cache must all yield consistent
//! value/action.
use crate::Result;
use crate::joint::qvi::{self, State};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One cached continuation decision at an information-state/time cell.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub time: f64,
    /// Discrete control mode (FSM/resource mode) this entry applies to.
    pub mode: usize,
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
///
/// Tracks cold/hot path state: a cache that has never recorded a hit is "cold";
/// once any hit occurs it transitions to "hot". The cold/hot distinction lets the
/// caller decide whether to treat a first-decision with extra conservatism.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ValueCache {
    entries: BTreeMap<String, CacheEntry>,
    order: Vec<String>,
    maximum_entries: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    /// Artifact hash that populated the current entries. `None` until the first
    /// insert. Any lookup/insert under a different hash invalidates the whole
    /// cache (pollution detection).
    last_hash: Option<String>,
    /// Whether any cache hit has ever been recorded. `false` = cold, `true` = hot.
    hot: bool,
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
            last_hash: None,
            hot: false,
        })
    }
    /// Returns `true` once at least one lookup has hit; `false` while the cache
    /// is still cold (no hits recorded yet).
    pub fn is_hot(&self) -> bool {
        self.hot
    }
    /// Returns `true` while the cache is cold (no hits recorded yet).
    pub fn is_cold(&self) -> bool {
        !self.hot
    }
    fn cache_key(artifact_hash: &str, mode: usize, time: f64, coordinates: &[i64]) -> String {
        let mut k = artifact_hash.to_owned();
        k.push('|');
        k.push_str(&mode.to_string());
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
    /// Take ownership of the cache for `artifact_hash` (insert path). If a
    /// different hash owns the cache, invalidate everything and record the new
    /// owner. This is cache pollution detection: a changed artifact invalidates
    /// every previously cached decision.
    fn take_ownership(&mut self, artifact_hash: &str) {
        match &self.last_hash {
            Some(h) if h == artifact_hash => {}
            _ => {
                self.entries.clear();
                self.order.clear();
                self.last_hash = Some(artifact_hash.to_owned());
            }
        }
    }
    pub fn lookup(
        &mut self,
        artifact_hash: &str,
        mode: usize,
        time: f64,
        domain: &qvi::Domain,
        state: &State,
    ) -> Result<Option<CacheEntry>> {
        let coordinates = Self::quantize(&domain.axes, state)?;
        let key = Self::cache_key(artifact_hash, mode, time, &coordinates);
        // Pollution detection: if a different artifact hash owns the cache, any
        // lookup for a different hash misses immediately — previously cached
        // decisions under the old hash were already invalidated when the new hash
        // took ownership at insert time. We do not clear here, so switching back
        // to the original owner does not spuriously lose its entries.
        if let Some(h) = &self.last_hash {
            if h != artifact_hash {
                self.misses += 1;
                return Ok(None);
            }
        } else {
            self.last_hash = Some(artifact_hash.to_owned());
        }
        if let Some(entry) = self.entries.get(&key) {
            self.hits += 1;
            self.hot = true;
            return Ok(Some(entry.clone()));
        }
        self.misses += 1;
        Ok(None)
    }
    pub fn insert(
        &mut self,
        artifact_hash: &str,
        mode: usize,
        time: f64,
        domain: &qvi::Domain,
        state: &State,
        entry: CacheEntry,
    ) -> Result<()> {
        self.take_ownership(artifact_hash);
        let coordinates = Self::quantize(&domain.axes, state)?;
        let key = Self::cache_key(artifact_hash, mode, time, &coordinates);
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
        if self.last_hash.as_deref() != Some(artifact_hash) {
            // A different hash is already tracked; nothing to invalidate for
            // this (stale) hash.
            return;
        }
        let keys: Vec<_> = self.entries.keys().cloned().collect();
        for key in keys {
            self.entries.remove(&key);
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
            self.evictions += 1;
        }
        self.last_hash = None;
        self.hot = false;
    }
    /// Drop all cache entries unconditionally. Used by callers that want to
    /// disable the cache or reset it after a detected pollution event.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.last_hash = None;
        self.hot = false;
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
    fn entry() -> CacheEntry {
        CacheEntry {
            time: 0.0,
            mode: 0,
            coordinates: vec![2, 2],
            choice: Choice::Wait("keep".to_owned()),
            value: 1.5,
            continuation_value: 1.5,
            operator_error_money: 0.01,
            next_review: 0.01,
        }
    }

    #[test]
    fn lookup_insert_roundtrip() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        cache
            .insert("hash", 0, 0.0, &domain, &state(0.5, 0.5), entry())
            .unwrap();
        let hit = cache
            .lookup("hash", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 1.5);
    }

    #[test]
    fn cache_key_includes_mode() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        let mut e0 = entry();
        e0.mode = 0;
        let mut e1 = entry();
        e1.mode = 1;
        e1.value = 9.0;
        cache
            .insert("hash", 0, 0.0, &domain, &state(0.5, 0.5), e0)
            .unwrap();
        cache
            .insert("hash", 1, 0.0, &domain, &state(0.5, 0.5), e1)
            .unwrap();
        // Same state/time but different mode must not collide.
        let hit = cache
            .lookup("hash", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 1.5);
        let hit = cache
            .lookup("hash", 1, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 9.0);
    }

    #[test]
    fn cache_key_includes_time() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        let mut e0 = entry();
        e0.time = 0.0;
        let mut e1 = entry();
        e1.time = 1.0;
        e1.value = 9.0;
        cache
            .insert("hash", 0, 0.0, &domain, &state(0.5, 0.5), e0)
            .unwrap();
        cache
            .insert("hash", 0, 1.0, &domain, &state(0.5, 0.5), e1)
            .unwrap();
        let hit = cache
            .lookup("hash", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert_eq!(hit.unwrap().value, 1.5);
        let hit = cache
            .lookup("hash", 0, 1.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert_eq!(hit.unwrap().value, 9.0);
    }

    #[test]
    fn outside_support_not_cached() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        // x = 2.0 is outside [0,1] support.
        let result = cache.insert(
            "hash",
            0,
            0.0,
            &domain,
            &state(2.0, 0.5),
            CacheEntry {
                time: 0.0,
                mode: 0,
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
                0,
                0.0,
                &domain,
                &state(0.5, 0.5),
                CacheEntry {
                    time: 0.0,
                    mode: 0,
                    coordinates: vec![2, 2],
                    choice: Choice::Wait("keep".to_owned()),
                    value: 1.0,
                    continuation_value: 1.0,
                    operator_error_money: 0.0,
                    next_review: 0.0,
                },
            )
            .unwrap();
        // Calling invalidate_version with the owning hash clears the cache.
        cache.invalidate_version("hash-a");
        let hit = cache
            .lookup("hash-a", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_none());
    }

    #[test]
    fn artifact_hash_change_invalidates_entire_cache() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        cache
            .insert(
                "hash-a",
                0,
                0.0,
                &domain,
                &state(0.5, 0.5),
                CacheEntry {
                    time: 0.0,
                    mode: 0,
                    coordinates: vec![2, 2],
                    choice: Choice::Wait("keep".to_owned()),
                    value: 1.0,
                    continuation_value: 1.0,
                    operator_error_money: 0.0,
                    next_review: 0.0,
                },
            )
            .unwrap();
        // Inserting under a different hash pollutes and invalidates all prior
        // entries; the new hash takes ownership.
        cache
            .insert(
                "hash-b",
                0,
                0.0,
                &domain,
                &state(0.5, 0.5),
                CacheEntry {
                    time: 0.0,
                    mode: 0,
                    coordinates: vec![2, 2],
                    choice: Choice::Wait("keep".to_owned()),
                    value: 2.0,
                    continuation_value: 2.0,
                    operator_error_money: 0.0,
                    next_review: 0.0,
                },
            )
            .unwrap();
        let hit = cache
            .lookup("hash-b", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 2.0);
        // A lookup under the old hash detects pollution and clears everything.
        let hit = cache
            .lookup("hash-a", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_none(), "stale artifact-hash entry must be evicted");
    }

    #[test]
    fn lookup_with_different_hash_misses_without_clearing() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        cache
            .insert(
                "hash-a",
                0,
                0.0,
                &domain,
                &state(0.5, 0.5),
                CacheEntry {
                    time: 0.0,
                    mode: 0,
                    coordinates: vec![2, 2],
                    choice: Choice::Wait("keep".to_owned()),
                    value: 1.0,
                    continuation_value: 1.0,
                    operator_error_money: 0.0,
                    next_review: 0.0,
                },
            )
            .unwrap();
        // A lookup under a different hash misses but does not clear the cache;
        // invalidation happens at insert time via take_ownership.
        let hit = cache
            .lookup("hash-b", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_none());
        // The old hash entry is still present (no invalidation at lookup time).
        let hit = cache
            .lookup("hash-a", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        // Inserting under hash-b now invalidates hash-a's entries.
        cache
            .insert(
                "hash-b",
                0,
                0.0,
                &domain,
                &state(0.5, 0.5),
                CacheEntry {
                    time: 0.0,
                    mode: 0,
                    coordinates: vec![2, 2],
                    choice: Choice::Wait("keep".to_owned()),
                    value: 2.0,
                    continuation_value: 2.0,
                    operator_error_money: 0.0,
                    next_review: 0.0,
                },
            )
            .unwrap();
        let hit = cache
            .lookup("hash-a", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_none(), "stale artifact hash must be evicted");
        let hit = cache
            .lookup("hash-b", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 2.0);
    }

    #[test]
    fn cold_and_hot_path_tracking() {
        let mut cache = ValueCache::new(4).unwrap();
        let domain = domain();
        assert!(cache.is_cold(), "fresh cache starts cold");
        cache
            .insert(
                "hash",
                0,
                0.0,
                &domain,
                &state(0.5, 0.5),
                CacheEntry {
                    time: 0.0,
                    mode: 0,
                    coordinates: vec![2, 2],
                    choice: Choice::Wait("keep".to_owned()),
                    value: 1.0,
                    continuation_value: 1.0,
                    operator_error_money: 0.0,
                    next_review: 0.0,
                },
            )
            .unwrap();
        // A miss does not make the cache hot.
        let _ = cache
            .lookup("hash", 0, 99.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(cache.is_cold(), "miss-only cache stays cold");
        // A hit makes it hot.
        let _ = cache
            .lookup("hash", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(cache.is_hot(), "any hit makes the cache hot");
    }
}
