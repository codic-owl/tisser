//! Bounded process-local incremental regeneration for explicitly public SSR routes.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct IsrConfig {
    pub enabled: bool,
    pub max_entries: usize,
    pub max_bytes: usize,
    pub max_entry_bytes: usize,
    /// Exact physical app-relative route patterns. Presence opts a page into
    /// request-time rendering (not the static export).
    pub routes: BTreeMap<String, IsrPolicy>,
}
impl Default for IsrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_entries: 256,
            max_bytes: 64 * 1024 * 1024,
            max_entry_bytes: 2 * 1024 * 1024,
            routes: BTreeMap::new(),
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct IsrPolicy {
    pub ttl_seconds: u64,
    pub stale_seconds: u64,
    pub tags: Vec<String>,
    pub cache_noindex: bool,
}
impl Default for IsrPolicy {
    fn default() -> Self {
        Self {
            ttl_seconds: 60,
            stale_seconds: 60,
            tags: vec![],
            cache_noindex: false,
        }
    }
}
impl IsrConfig {
    pub(crate) fn validate(&self, runtime: bool) -> Result<()> {
        ensure!(
            !self.enabled || runtime,
            "isr.enabled requires routing.runtime"
        );
        ensure!(
            (1..=10_000).contains(&self.max_entries)
                && (1..=1024 * 1024 * 1024).contains(&self.max_bytes)
                && (1..=self.max_bytes).contains(&self.max_entry_bytes),
            "invalid ISR cache limits"
        );
        for (pattern, policy) in &self.routes {
            crate::routing::RoutePattern::parse(pattern)?;
            ensure!(
                (1..=31_536_000).contains(&policy.ttl_seconds)
                    && policy.stale_seconds <= 31_536_000,
                "invalid ISR lifetime for {pattern}"
            );
            ensure!(
                policy.tags.len() <= 32
                    && policy.tags.iter().all(|tag| !tag.is_empty()
                        && tag.len() <= 128
                        && tag
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric()
                                || matches!(b, b'-' | b'_' | b':' | b'.'))),
                "invalid ISR tags for {pattern}"
            );
        }
        Ok(())
    }
    pub(crate) fn policy(&self, pattern: &str) -> Option<&IsrPolicy> {
        self.enabled.then(|| self.routes.get(pattern)).flatten()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Bypass,
    Miss,
    Hit,
    Stale,
}
impl Status {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Bypass => "BYPASS",
            Self::Miss => "MISS",
            Self::Hit => "HIT",
            Self::Stale => "STALE",
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IsrStats {
    pub entries: usize,
    pub bytes: usize,
    pub in_flight: usize,
}

#[derive(Clone)]
pub(crate) enum Completed<T> {
    Ready(Option<Arc<T>>),
    Failed,
}
struct Cached<T> {
    value: Arc<T>,
    bytes: usize,
    inserted: Instant,
    used: u64,
    tags: Vec<String>,
}
impl<T> Clone for Cached<T> {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
            bytes: self.bytes,
            inserted: self.inserted,
            used: self.used,
            tags: self.tags.clone(),
        }
    }
}
pub(crate) struct Flight<T> {
    tags: Vec<String>,
    result: watch::Sender<Option<Completed<T>>>,
}
impl<T: Clone> Flight<T> {
    pub(crate) async fn wait(&self) -> Completed<T> {
        let mut rx = self.result.subscribe();
        loop {
            if let Some(value) = rx.borrow().clone() {
                return value;
            }
            if rx.changed().await.is_err() {
                return Completed::Failed;
            }
        }
    }
}
pub(crate) struct Start<T> {
    pub flight: Arc<Flight<T>>,
    pub permit: OwnedSemaphorePermit,
}
pub(crate) enum Lookup<T> {
    Hit(Arc<T>),
    Stale(Arc<T>, Option<Start<T>>),
    Wait(Arc<Flight<T>>),
    Start(Start<T>),
    Busy,
}

struct State<T> {
    entries: BTreeMap<String, Cached<T>>,
    flights: BTreeMap<String, Arc<Flight<T>>>,
    bytes: usize,
    sequence: u64,
}
impl<T> Default for State<T> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            flights: BTreeMap::new(),
            bytes: 0,
            sequence: 0,
        }
    }
}
pub(crate) struct Cache<T> {
    limits: IsrConfig,
    state: Mutex<State<T>>,
}
impl<T: Clone> Cache<T> {
    pub(crate) fn new(limits: IsrConfig) -> Self {
        Self {
            limits,
            state: Mutex::new(State::default()),
        }
    }
    fn remove(state: &mut State<T>, key: &str) {
        if let Some(old) = state.entries.remove(key) {
            state.bytes -= old.bytes;
        }
    }
    fn evict(&self, state: &mut State<T>) {
        while state.entries.len() > self.limits.max_entries || state.bytes > self.limits.max_bytes {
            let key = state
                .entries
                .iter()
                .min_by_key(|(_, v)| v.used)
                .map(|(k, _)| k.clone())
                .expect("nonempty ISR cache");
            Self::remove(state, &key);
        }
    }
    pub(crate) fn request(
        &self,
        key: &str,
        policy: &IsrPolicy,
        slots: &Arc<Semaphore>,
    ) -> Lookup<T> {
        let mut state = self.state.lock().expect("ISR cache lock");
        state.sequence = state.sequence.saturating_add(1);
        let sequence = state.sequence;
        let mut stale = None;
        if let Some(entry) = state.entries.get_mut(key) {
            entry.used = sequence;
            let age = entry.inserted.elapsed();
            if age < Duration::from_secs(policy.ttl_seconds) {
                return Lookup::Hit(entry.value.clone());
            }
            if age < Duration::from_secs(policy.ttl_seconds + policy.stale_seconds) {
                stale = Some(entry.value.clone());
            } else {
                Self::remove(&mut state, key);
            }
        }
        if let Some(flight) = state.flights.get(key) {
            return stale.map_or_else(
                || Lookup::Wait(flight.clone()),
                |value| Lookup::Stale(value, None),
            );
        }
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            return stale.map_or(Lookup::Busy, |v| Lookup::Stale(v, None));
        };
        let flight = Arc::new(Flight {
            tags: policy.tags.clone(),
            result: watch::channel(None).0,
        });
        state.flights.insert(key.to_owned(), flight.clone());
        let start = Start { flight, permit };
        match stale {
            Some(value) => Lookup::Stale(value, Some(start)),
            None => Lookup::Start(start),
        }
    }
    pub(crate) fn finish(
        &self,
        key: &str,
        flight: &Arc<Flight<T>>,
        result: Completed<T>,
        size: Option<usize>,
    ) {
        let mut state = self.state.lock().expect("ISR cache lock");
        // Invalidation removes the flight. A late result can finish its own
        // waiters but must not repopulate a newer cache generation.
        if state
            .flights
            .get(key)
            .is_some_and(|v| Arc::ptr_eq(v, flight))
        {
            state.flights.remove(key);
            if let Completed::Ready(value) = &result {
                Self::remove(&mut state, key);
                if let (Some(value), Some(bytes)) = (value, size)
                    && bytes <= self.limits.max_entry_bytes
                {
                    state.sequence = state.sequence.saturating_add(1);
                    let used = state.sequence;
                    state.bytes += bytes;
                    state.entries.insert(
                        key.to_owned(),
                        Cached {
                            value: value.clone(),
                            bytes,
                            inserted: Instant::now(),
                            used,
                            tags: flight.tags.clone(),
                        },
                    );
                    self.evict(&mut state);
                }
            }
        }
        drop(state);
        flight.result.send_replace(Some(result));
    }
    pub(crate) fn invalidate_path(&self, key: &str) -> bool {
        let mut s = self.state.lock().expect("ISR cache lock");
        let existed = s.entries.contains_key(key);
        Self::remove(&mut s, key);
        existed | s.flights.remove(key).is_some()
    }
    pub(crate) fn invalidate_tag(&self, tag: &str) -> usize {
        let mut s = self.state.lock().expect("ISR cache lock");
        let keys: BTreeSet<_> = s
            .entries
            .iter()
            .filter(|(_, v)| v.tags.iter().any(|t| t == tag))
            .map(|(k, _)| k.clone())
            .chain(
                s.flights
                    .iter()
                    .filter(|(_, v)| v.tags.iter().any(|t| t == tag))
                    .map(|(k, _)| k.clone()),
            )
            .collect();
        for key in &keys {
            Self::remove(&mut s, key);
            s.flights.remove(key);
        }
        keys.len()
    }
    pub(crate) fn stats(&self) -> IsrStats {
        let s = self.state.lock().expect("ISR cache lock");
        IsrStats {
            entries: s.entries.len(),
            bytes: s.bytes,
            in_flight: s.flights.len(),
        }
    }
    /// Transfer only dependency-compatible entries to a new runtime snapshot.
    /// Flights stay with their original snapshot, never the new one.
    pub(crate) fn inherit(&self, old: &Self, valid: impl Fn(&str, &T) -> bool) {
        let prior = old.state.lock().expect("ISR cache lock");
        let mut next = self.state.lock().expect("ISR cache lock");
        next.sequence = prior.sequence;
        for (key, entry) in &prior.entries {
            if entry.bytes <= self.limits.max_entry_bytes && valid(key, &entry.value) {
                next.bytes += entry.bytes;
                next.entries.insert(key.clone(), entry.clone());
            }
        }
        self.evict(&mut next);
    }
}
