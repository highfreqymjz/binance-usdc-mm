//! A value held once and referred to from many places of an immutable model.
//!
//! A compiled joint model repeats the same kernel rows and the same Hawkes
//! parameters for every mode and observation. [`Shared`] keeps one
//! allocation behind every equal occurrence. It reads as the value itself,
//! and its serialized form is the value's: a model written to a release
//! file or a journal record is the same bytes as before. Writing through it
//! copies the value first unless this is the only holder, so sharing never
//! changes what another holder reads.
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Shared<T>(Arc<T>);

impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(value))
    }
    /// Both refer to the one allocation.
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}
impl<T> From<T> for Shared<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}
impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}
impl<T> std::ops::Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}
impl<T: Clone> std::ops::DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::make_mut(&mut self.0)
    }
}
impl<'a, T> IntoIterator for &'a Shared<Vec<T>> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Replaces every value equal to an earlier one by a reference to it.
/// Equality is of the serialized form, which is what a model's identity is
/// computed from.
pub struct Interner<T> {
    seen: std::collections::HashMap<[u8; 32], Shared<T>>,
}
impl<T: Serialize> Interner<T> {
    pub fn new() -> Self {
        Self {
            seen: std::collections::HashMap::new(),
        }
    }
    /// The identity of a value: the hash of its serialized form.
    pub fn key(value: &T) -> crate::Result<[u8; 32]> {
        use sha2::{Digest, Sha256};
        struct Hashing(Sha256);
        impl std::io::Write for Hashing {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.update(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut hashing = std::io::BufWriter::with_capacity(1 << 16, Hashing(Sha256::new()));
        serde_json::to_writer(&mut hashing, value).map_err(|e| e.to_string())?;
        let hashing = hashing.into_inner().map_err(|e| e.to_string())?;
        Ok(hashing.0.finalize().into())
    }
    /// The first value registered under `key`.
    pub fn first(&self, key: &[u8; 32]) -> Option<Shared<T>> {
        self.seen.get(key).cloned()
    }
    /// Registers `value` as the one later equal values refer to.
    pub fn register(&mut self, key: [u8; 32], value: &Shared<T>) {
        self.seen.entry(key).or_insert_with(|| value.clone());
    }
    pub fn intern(&mut self, value: &mut Shared<T>) -> crate::Result<()> {
        let key = Self::key(value)?;
        match self.first(&key) {
            Some(first) => *value = first,
            None => self.register(key, value),
        }
        Ok(())
    }
}
impl<T: Serialize> Default for Interner<T> {
    fn default() -> Self {
        Self::new()
    }
}
