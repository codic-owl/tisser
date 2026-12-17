//! Explicit request-time data for a physical HTML route. Identity-bearing
//! request context is available only to uncached server rendering.
use crate::middleware::Request;
use serde_json::Value;

#[derive(Clone)]
pub struct Context {
    pub pattern: String,
    pub endpoint: String,
    pub params: Value,
    pub request: Option<Request>,
    pub cache: Cache,
}

use anyhow::{Context as _, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

/// Opt-in process-local cache for *shared*, non-personalized data.
/// Keys include the operation, typed arguments and policy. No request or
/// identity is implicitly captured. The loader must be safe to share.
#[derive(Clone)]
pub struct Cache(Arc<Inner>);
struct Inner {
    storage: crate::isr::Cache<Vec<u8>>,
    slots: Arc<Semaphore>,
    loader_timeout: Duration,
}
#[derive(Clone, Debug)]
pub struct Limits {
    pub max_entries: usize,
    pub max_bytes: usize,
    pub max_entry_bytes: usize,
    pub max_concurrent: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entries: 256,
            max_bytes: 32 * 1024 * 1024,
            max_entry_bytes: 1024 * 1024,
            max_concurrent: 16,
        }
    }
}
#[derive(Clone, Debug)]
pub struct Policy {
    pub ttl_seconds: u64,
    pub tags: Vec<String>,
}
impl Policy {
    pub fn ttl(seconds: u64) -> Self {
        Self {
            ttl_seconds: seconds,
            tags: Vec::new(),
        }
    }
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }
}
impl Default for Cache {
    fn default() -> Self {
        Self::new(Limits::default()).expect("valid defaults")
    }
}
impl Cache {
    pub fn new(limits: Limits) -> Result<Self> {
        Self::new_with_timeout(limits, 30)
    }
    /// Bound the asynchronous loader independently of an individual HTTP caller.
    pub fn new_with_timeout(limits: Limits, timeout_seconds: u64) -> Result<Self> {
        ensure!(
            (1..=3600).contains(&timeout_seconds),
            "invalid data cache loader timeout"
        );
        let config = crate::isr::IsrConfig {
            max_entries: limits.max_entries,
            max_bytes: limits.max_bytes,
            max_entry_bytes: limits.max_entry_bytes,
            ..Default::default()
        };
        config.validate(false)?;
        ensure!(
            (1..=128).contains(&limits.max_concurrent),
            "invalid data cache concurrency"
        );
        Ok(Self(Arc::new(Inner {
            storage: crate::isr::Cache::new(config),
            slots: Arc::new(Semaphore::new(limits.max_concurrent)),
            loader_timeout: Duration::from_secs(timeout_seconds),
        })))
    }
    pub fn stats(&self) -> crate::isr::IsrStats {
        self.0.storage.stats()
    }
    pub fn invalidate_tag(&self, tag: &str) -> usize {
        self.0.storage.invalidate_tag(tag)
    }
    /// Execute a shared data lookup. Concurrent identical calls share one
    /// loader; errors are not cached. A detached generation cannot repopulate
    /// the cache after tag invalidation. Never use this for secrets or
    /// request-specific data.
    pub async fn get_or_load_shared<T, K, F, Fut>(
        &self,
        operation: &str,
        arguments: &K,
        mut policy: Policy,
        load: F,
    ) -> Result<T>
    where
        T: Serialize + DeserializeOwned + Send + 'static,
        K: Serialize + ?Sized,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        ensure!(
            !operation.is_empty() && operation.len() <= 200,
            "invalid data cache operation"
        );
        ensure!(
            (1..=31_536_000).contains(&policy.ttl_seconds),
            "invalid data cache TTL"
        );
        ensure!(
            policy.tags.len() <= 32
                && policy.tags.iter().all(|tag| !tag.is_empty()
                    && tag.len() <= 128
                    && tag.bytes().all(
                        |b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.')
                    )),
            "invalid data cache tags"
        );
        policy.tags.sort();
        policy.tags.dedup();
        let mut args = serde_json::to_value(arguments)?;
        args.sort_all_objects();
        let key = blake3::hash(&serde_json::to_vec(&(
            operation,
            std::any::type_name::<T>(),
            args,
            policy.ttl_seconds,
            &policy.tags,
        ))?)
        .to_hex()
        .to_string();
        let policy = crate::isr::IsrPolicy {
            ttl_seconds: policy.ttl_seconds,
            stale_seconds: 0,
            tags: policy.tags,
            cache_noindex: false,
        };
        use crate::isr::{Completed, Lookup};
        let result = match self.0.storage.request(&key, &policy, &self.0.slots) {
            Lookup::Hit(value) => Completed::Ready(Some(value)),
            Lookup::Wait(flight) => flight.wait().await,
            Lookup::Start(start) => {
                let flight = start.flight.clone();
                let cache = self.clone();
                tokio::spawn(async move {
                    let _permit = start.permit;
                    let timeout = cache.0.loader_timeout;
                    let loaded = tokio::spawn(async move {
                        let value = tokio::time::timeout(timeout, async { load().await })
                            .await
                            .context("shared data loader deadline exceeded")??;
                        serde_json::to_vec(&value).context("serialize shared data")
                    })
                    .await;
                    let (result, size) = match loaded {
                        Ok(Ok(bytes)) => {
                            let size = bytes.len().saturating_add(512);
                            (Completed::Ready(Some(Arc::new(bytes))), Some(size))
                        }
                        _ => (Completed::Failed, None),
                    };
                    drop(_permit);
                    cache.0.storage.finish(&key, &start.flight, result, size);
                });
                flight.wait().await
            }
            Lookup::Busy => anyhow::bail!("data cache loader concurrency limit reached"),
            Lookup::Stale(..) => unreachable!("no stale data policy"),
        };
        match result {
            Completed::Ready(Some(value)) => Ok(serde_json::from_slice(&value)?),
            _ => anyhow::bail!("shared data loader failed"),
        }
    }
}
