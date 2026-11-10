//! Exact-state, discardable decision memoization. This does not solve a grid:
//! misses call the bounded local decision operator over an offline value artifact.
//! A key includes immutable artifact identity, mode, physical time and exact
//! coordinate bits. No neighboring state's action is reused without recomputation.
//! Both the entry map and FIFO index are bounded by `maximum_entries`.
use crate::Result;
use crate::joint::qvi::{self, State};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One cached decision at an exact information state and physical time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub time: f64,
    /// Discrete control mode (FSM/resource mode) this entry applies to.
    pub mode: usize,
    /// Exact IEEE-754 coordinate bits, populated by insertion.
    pub coordinates: Vec<u64>,
    pub choice: qvi::Choice,
    pub value: f64,
    pub continuation_value: f64,
    /// Identified operator error, if supplied. Memoization never manufactures a bound.
    pub operator_error_money: Option<f64>,
    pub next_review: f64,
}

/// Sparse continuation-value cache. Bounded by `maximum_entries`; oldest entries
/// are evicted first (FIFO) to keep memory predictable.
///
/// Tracks cold/hot path state: a cache that has never recorded a hit is "cold";
/// once any hit occurs it transitions to "hot". The cold/hot distinction lets the
/// caller report cache activity; it must not change admission or policy semantics.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ValueCache {
    entries: BTreeMap<String, CacheEntry>,
    order: Vec<String>,
    maximum_entries: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    /// Artifact hash that populated the current entries. `None` until the first
    /// insert. Insertion under a different hash invalidates the whole cache;
    /// stale lookups only miss.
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
    fn cache_key(artifact_hash: &str, mode: usize, time: f64, coordinates: &[u64]) -> String {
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
    fn exact_coordinates(
        domain: &qvi::Domain,
        state: &State,
        mode: usize,
        time: f64,
    ) -> Result<Vec<u64>> {
        if !time.is_finite() || mode != state.mode || mode >= domain.modes {
            return Err("invalid cache time or mode".into());
        }
        if domain.axes.len() != state.coordinates.len() {
            return Err("cache coordinate dimension mismatch".into());
        }
        let mut coordinates = Vec::with_capacity(domain.axes.len());
        for (axis, x) in domain.axes.iter().zip(&state.coordinates) {
            if axis.is_empty()
                || axis.iter().any(|v| !v.is_finite())
                || axis.windows(2).any(|w| w[0] >= w[1])
                || !x.is_finite()
                || *x < axis[0]
                || *x > axis[axis.len() - 1]
            {
                return Err("state outside cache support".into());
            }
            coordinates.push(x.to_bits());
        }
        Ok(coordinates)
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
                self.hot = false;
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
        let coordinates = Self::exact_coordinates(domain, state, mode, time)?;
        let key = Self::cache_key(artifact_hash, mode, time, &coordinates);
        // A stale reader must not evict the active release's cache. Only an
        // insertion switches ownership; an unpopulated or other version misses.
        if self.last_hash.as_deref() != Some(artifact_hash) {
            self.misses += 1;
            return Ok(None);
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
        mut entry: CacheEntry,
    ) -> Result<()> {
        if self.maximum_entries == 0 {
            return Err("value cache must have at least one entry".into());
        }
        let coordinates = Self::exact_coordinates(domain, state, mode, time)?;
        let key = Self::cache_key(artifact_hash, mode, time, &coordinates);
        self.take_ownership(artifact_hash);
        entry.time = time;
        entry.mode = mode;
        entry.coordinates = coordinates;
        if self.entries.len() >= self.maximum_entries
            && !self.entries.contains_key(&key)
            && let Some(oldest) = self.order.first().cloned()
        {
            self.entries.remove(&oldest);
            self.order.remove(0);
            self.evictions += 1;
        }
        if self.entries.insert(key.clone(), entry).is_none() {
            self.order.push(key);
        }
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
            modes: 2,
            simplex_prefix: 0,
            maximum_nodes: 50,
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
            operator_error_money: Some(0.01),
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
            .insert(
                "hash",
                1,
                0.0,
                &domain,
                &State {
                    mode: 1,
                    coordinates: vec![0.5, 0.5],
                },
                e1,
            )
            .unwrap();
        // Same state/time but different mode must not collide.
        let hit = cache
            .lookup("hash", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 1.5);
        let hit = cache
            .lookup(
                "hash",
                1,
                0.0,
                &domain,
                &State {
                    mode: 1,
                    coordinates: vec![0.5, 0.5],
                },
            )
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
                operator_error_money: Some(0.0),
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
                    operator_error_money: Some(0.0),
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
                    operator_error_money: Some(0.0),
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
                    operator_error_money: Some(0.0),
                    next_review: 0.0,
                },
            )
            .unwrap();
        let hit = cache
            .lookup("hash-b", 0, 0.0, &domain, &state(0.5, 0.5))
            .unwrap();
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().value, 2.0);
        // A lookup under the old hash misses without evicting the current release.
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
                    operator_error_money: Some(0.0),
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
                    operator_error_money: Some(0.0),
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
                    operator_error_money: Some(0.0),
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
