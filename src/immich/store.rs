use std::collections::HashSet;

use anyhow::Result;
use bytes::Bytes;

use crate::cache::Cache;

/// Stores only server-generated keys, which must already include the authorized account scope.
#[derive(Clone)]
pub(crate) struct Store(Cache);

impl Store {
    pub(crate) fn new(cache: Cache) -> Self {
        Self(cache)
    }

    pub(crate) async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        self.0.photo_get(key).await
    }

    pub(crate) async fn contains(&self, key: &str) -> Result<bool> {
        self.0.photo_contains(key).await
    }

    pub(crate) async fn put(&self, key: &str, data: Bytes, pinned: bool) -> Result<()> {
        self.0.photo_put(key, data, pinned).await
    }

    pub(crate) async fn remove_prefix(&self, prefix: &str) -> Result<()> {
        self.0.photo_remove_prefix(prefix).await
    }

    pub(crate) async fn pin_prefix(&self, prefix: &str, pinned: bool) -> Result<()> {
        self.0.photo_pin_prefix(prefix, pinned).await
    }

    pub(crate) async fn keys(&self, prefix: &str) -> Result<HashSet<String>> {
        self.0.photo_keys(prefix).await
    }
}
