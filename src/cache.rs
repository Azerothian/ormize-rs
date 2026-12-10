//! The read cache (ormize `read-cache`, gqlize's `options.cache`): finds and
//! counts answered from a store, off unless configured.
//!
//! Invalidation is by generation, not by listing keys: each tag (a model
//! name) has a counter, every key embeds the counters of the tags its read
//! touched, and a write bumps them. An entry written before the bump is never
//! looked up again and ages out of the store, so a write in one process
//! invalidates what another cached (with a shared store), and the store never
//! tracks which keys belong to which model.
//!
//! What is cached, and what is not:
//!
//! - reads on the connection itself; a read inside a transaction (a write's
//!   own reads, a Postgres RLS request) sees state the cache must not keep;
//! - not a model that opts out (`definition.cache: false`), one in
//!   [`CacheOptions::exclude`], nor (by default) one with find / count hooks,
//!   whose output may depend on the caller ([`HookPolicy`]);
//! - [`CacheOptions::vary`] partitions entries by something about the caller
//!   the query does not show (a row scope is in the query already).
//!
//! A write through the model layer bumps the generation of the model it
//! wrote and of every model (and join table) its associations reach,
//! transitively ([`write_tags`]): a nested write can touch any of them, and
//! a read that filters through a relationship tags the models it reaches
//! ([`read_tags`]), so both sides meet on the same tags. A host that writes
//! behind the model layer's back calls [`ReadCache::invalidate`] or
//! [`ReadCache::clear`].

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::Value;

/// A store's future.
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// Where the cache keeps entries (ormize `CacheStore`). Values are opaque
/// strings.
pub trait CacheStore: Send + Sync {
    /// The current generation of each tag, in order (0 for a new tag).
    fn versions<'a>(&'a self, tags: &'a [String]) -> StoreFuture<'a, Vec<u64>>;
    fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Option<String>>;
    /// Keep `value` for `ttl`; the store may evict it sooner.
    fn set<'a>(&'a self, key: &'a str, value: String, ttl: Duration) -> StoreFuture<'a, ()>;
    fn invalidate<'a>(&'a self, tags: &'a [String]) -> StoreFuture<'a, ()>;
    /// Drop every entry and every generation.
    fn clear(&self) -> StoreFuture<'_, ()>;
}

#[derive(Default)]
struct MemoryState {
    versions: HashMap<String, u64>,
    /// LRU order: the front is evicted first.
    entries: IndexMap<String, (String, Instant)>,
}

/// An in-process LRU store (ormize `MemoryCacheStore`).
pub struct MemoryCacheStore {
    max_entries: usize,
    state: Mutex<MemoryState>,
}

impl MemoryCacheStore {
    pub fn new(max_entries: usize) -> Self {
        MemoryCacheStore {
            max_entries: max_entries.max(1),
            state: Mutex::new(MemoryState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, MemoryState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Entries held now (expired ones included until touched).
    pub fn len(&self) -> usize {
        self.state().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for MemoryCacheStore {
    fn default() -> Self {
        MemoryCacheStore::new(1000)
    }
}

fn ready<'a, T: Send + 'a>(v: T) -> StoreFuture<'a, T> {
    Box::pin(std::future::ready(Ok(v)))
}

impl CacheStore for MemoryCacheStore {
    fn versions<'a>(&'a self, tags: &'a [String]) -> StoreFuture<'a, Vec<u64>> {
        let s = self.state();
        ready(
            tags.iter()
                .map(|t| s.versions.get(t).copied().unwrap_or(0))
                .collect(),
        )
    }

    fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Option<String>> {
        let mut s = self.state();
        let hit = match s.entries.shift_remove(key) {
            Some((v, expires)) if expires > Instant::now() => {
                s.entries.insert(key.to_string(), (v.clone(), expires));
                Some(v)
            }
            _ => None,
        };
        ready(hit)
    }

    fn set<'a>(&'a self, key: &'a str, value: String, ttl: Duration) -> StoreFuture<'a, ()> {
        let mut s = self.state();
        s.entries.shift_remove(key);
        s.entries
            .insert(key.to_string(), (value, Instant::now() + ttl));
        while s.entries.len() > self.max_entries {
            s.entries.shift_remove_index(0);
        }
        ready(())
    }

    fn invalidate<'a>(&'a self, tags: &'a [String]) -> StoreFuture<'a, ()> {
        let mut s = self.state();
        for t in tags {
            *s.versions.entry(t.clone()).or_insert(0) += 1;
        }
        ready(())
    }

    fn clear(&self) -> StoreFuture<'_, ()> {
        let mut s = self.state();
        s.entries.clear();
        s.versions.clear();
        ready(())
    }
}

/// What to do with a model that has find / count hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HookPolicy {
    /// Leave it uncached (the default): a hit would skip hooks whose output
    /// may depend on who is asking.
    #[default]
    Bypass,
    /// Cache it anyway (the hooks answer the same for everyone, or `vary`
    /// covers what they depend on).
    Cache,
}

/// One read the cache is deciding about.
#[derive(Debug, Clone)]
pub struct CacheRequest<'a> {
    pub model: &'a str,
    /// `findAll` or `count`.
    pub operation: &'static str,
}

/// Leaves a read uncached when it answers true.
pub type ExcludeFn = Arc<dyn Fn(&CacheRequest<'_>) -> bool + Send + Sync>;
/// The part of the request context that partitions the cache.
pub type VaryFn = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// gqlize `CacheOptions`.
#[derive(Clone)]
pub struct CacheOptions {
    pub store: Arc<dyn CacheStore>,
    /// How long an entry lives (default 60 s; a definition's `cache.ttl`, in
    /// ms, overrides it).
    pub ttl: Duration,
    /// The largest serialized result stored, in bytes (default 1 MiB; 0: no
    /// limit). A larger one is returned but not kept.
    pub max_entry_size: usize,
    /// Models never cached.
    pub exclude: Vec<String>,
    /// Reads never cached, by predicate.
    pub exclude_if: Option<ExcludeFn>,
    pub hooks: HookPolicy,
    /// Concurrent identical reads share one database call (default on).
    pub dedupe: bool,
    /// Partition entries by something about the caller (from the request
    /// context); it goes into the key.
    pub vary: Option<VaryFn>,
}

impl CacheOptions {
    pub fn new(store: Arc<dyn CacheStore>) -> Self {
        CacheOptions {
            store,
            ttl: Duration::from_secs(60),
            max_entry_size: 1024 * 1024,
            exclude: Vec::new(),
            exclude_if: None,
            hooks: HookPolicy::Bypass,
            dedupe: true,
            vary: None,
        }
    }
}

/// The read cache of one registry.
pub struct ReadCache {
    pub options: CacheOptions,
    /// Reads in flight, by entry key: concurrent identical reads share one.
    inflight: Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Option<String>>>>>,
}

impl std::fmt::Debug for ReadCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadCache")
            .field("ttl", &self.options.ttl)
            .field("max_entry_size", &self.options.max_entry_size)
            .field("exclude", &self.options.exclude)
            .field("hooks", &self.options.hooks)
            .finish_non_exhaustive()
    }
}

impl ReadCache {
    pub fn new(options: CacheOptions) -> Self {
        ReadCache {
            options,
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// ormize `ReadCache.read`: the stored answer for `shape` under `tags`,
    /// or `fetch`'s, stored for next time. With `dedupe` on, concurrent
    /// identical misses share one `fetch` (each caller decodes its own
    /// copy); a failed or unencodable shared fetch makes the others fetch
    /// for themselves.
    pub async fn read<T, E, F, Fut>(
        &self,
        shape: &str,
        tags: &[String],
        ttl: Duration,
        fetch: F,
        encode: impl Fn(&T) -> Option<String>,
        decode: impl Fn(&str) -> Option<T>,
    ) -> Result<T, E>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let (key, hit) = self.lookup(shape, tags).await;
        if let Some(v) = hit.as_deref().and_then(&decode) {
            return Ok(v);
        }
        let Some(key) = key else {
            return fetch().await;
        };
        if !self.options.dedupe {
            let v = fetch().await?;
            if let Some(text) = encode(&v) {
                self.store(&key, text, ttl).await;
            }
            return Ok(v);
        }
        let cell = {
            let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            inflight.entry(key.clone()).or_default().clone()
        };
        let mut mine: Option<Result<T, E>> = None;
        let encoded = cell
            .get_or_init(|| async {
                let r = fetch().await;
                let text = r.as_ref().ok().and_then(&encode);
                mine = Some(r);
                text
            })
            .await
            .clone();
        {
            let mut inflight = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            if inflight.get(&key).is_some_and(|c| Arc::ptr_eq(c, &cell)) {
                inflight.remove(&key);
            }
        }
        if let Some(r) = mine {
            if let (Ok(_), Some(text)) = (&r, encoded) {
                self.store(&key, text, ttl).await;
            }
            return r;
        }
        match encoded.as_deref().and_then(&decode) {
            Some(v) => Ok(v),
            None => fetch().await,
        }
    }

    /// Whether `model`'s `operation` may be cached at all; its TTL if so.
    pub fn admits(&self, m: &crate::model::Model, operation: &'static str) -> Option<Duration> {
        let ttl = match &m.definition.cache {
            Some(Value::Bool(false)) => return None,
            Some(Value::Object(o)) => o
                .get("ttl")
                .and_then(|t| t.as_u64())
                .map(Duration::from_millis)
                .unwrap_or(self.options.ttl),
            _ => self.options.ttl,
        };
        if self.options.exclude.iter().any(|e| e == &m.name) {
            return None;
        }
        if let Some(f) = &self.options.exclude_if {
            if f(&CacheRequest {
                model: &m.name,
                operation,
            }) {
                return None;
            }
        }
        let hooks: &[&str] = if operation == "count" {
            &["beforeCount", "afterCount"]
        } else {
            &["beforeFind", "afterFind"]
        };
        if self.options.hooks == HookPolicy::Bypass
            && hooks.iter().any(|h| m.methods.hooks.contains_key(*h))
        {
            return None;
        }
        Some(ttl)
    }

    fn key(shape: &str, versions: &[u64]) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(shape.as_bytes());
        for v in versions {
            h.update(v.to_le_bytes());
        }
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A cached answer for `shape` under `tags`, or the key to store one at.
    /// A failing store never fails a read: it reads as a miss.
    pub async fn lookup(&self, shape: &str, tags: &[String]) -> (Option<String>, Option<String>) {
        let versions = match self.options.store.versions(tags).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "gqlize: read cache store failed");
                return (None, None);
            }
        };
        let key = Self::key(shape, &versions);
        match self.options.store.get(&key).await {
            Ok(hit) => (Some(key), hit),
            Err(e) => {
                tracing::warn!(error = %e, "gqlize: read cache store failed");
                (None, None)
            }
        }
    }

    pub async fn store(&self, key: &str, value: String, ttl: Duration) {
        if self.options.max_entry_size != 0 && value.len() > self.options.max_entry_size {
            return;
        }
        if let Err(e) = self.options.store.set(key, value, ttl).await {
            tracing::warn!(error = %e, "gqlize: read cache store failed");
        }
    }

    /// Bump `models`' generations: their cached reads are gone.
    pub async fn invalidate(&self, models: &[String]) {
        if let Err(e) = self.options.store.invalidate(models).await {
            tracing::warn!(error = %e, "gqlize: read cache store failed");
        }
    }

    /// Drop everything.
    pub async fn clear(&self) {
        if let Err(e) = self.options.store.clear().await {
            tracing::warn!(error = %e, "gqlize: read cache store failed");
        }
    }
}

// ----- tags ---------------------------------------------------------------------

/// The tag of a join table no model represents.
fn join_tag(table: &str) -> String {
    format!("join:{table}")
}

fn all_tags(registry: &crate::model::Registry) -> std::collections::BTreeSet<String> {
    let mut out: std::collections::BTreeSet<String> = registry.models.keys().cloned().collect();
    for m in registry.models.values() {
        for a in m.associations.values() {
            if let Some(j) = &a.join {
                out.insert(join_tag(&j.table));
            }
        }
    }
    out
}

/// Walk a portable `where` on `model`, adding the models its relationship
/// filters reach. `false`: a key it cannot account for (tag everything).
fn where_tags(
    registry: &crate::model::Registry,
    model: &str,
    w: &Value,
    out: &mut std::collections::BTreeSet<String>,
) -> bool {
    let Some(m) = registry.model(model) else {
        return false;
    };
    let Value::Object(o) = w else {
        return w.is_null()
            || w.is_array()
                && w.as_array()
                    .is_some_and(|a| a.iter().all(|x| where_tags(registry, model, x, out)));
    };
    for (k, v) in o {
        match k.as_str() {
            "and" | "or" | "not" => {
                let items: Vec<&Value> = match v {
                    Value::Array(a) => a.iter().collect(),
                    other => vec![other],
                };
                if !items.iter().all(|x| where_tags(registry, model, x, out)) {
                    return false;
                }
            }
            _ if m.fields.contains_key(k) => {}
            _ => {
                let Some(a) = m.associations.get(k) else {
                    return false;
                };
                out.insert(a.target.clone());
                if let Some(j) = &a.join {
                    out.insert(join_tag(&j.table));
                }
                if let Some(t) = &a.through {
                    out.insert(t.clone());
                }
                let Value::Object(inner) = v else {
                    return false;
                };
                for (qk, qv) in inner {
                    let ok = match qk.as_str() {
                        "some" | "none" | "every" | "is" | "isNot" => {
                            where_tags(registry, &a.target, qv, out)
                        }
                        _ => where_tags(
                            registry,
                            &a.target,
                            &Value::Object([(qk.clone(), qv.clone())].into_iter().collect()),
                            out,
                        ),
                    };
                    if !ok {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// The tags a read of `model` depends on: the model, every model its
/// filters and required relations reach, and (for a read linked to a parent
/// row) every plain join table.
pub fn read_tags(
    registry: &crate::model::Registry,
    model: &str,
    q: &crate::read::ListQuery,
) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    out.insert(model.to_string());
    let mut ok = [&q.where_, &q.scope_where]
        .into_iter()
        .flatten()
        .all(|w| where_tags(registry, model, w, &mut out));
    // a required relationship's scope, on the model its path reaches
    for (path, w) in &q.required_scope {
        let mut target = registry.model(model);
        for rel in path.split('.') {
            target = target
                .and_then(|m| m.associations.get(rel))
                .and_then(|a| registry.model(&a.target));
        }
        match target {
            Some(t) => ok &= where_tags(registry, &t.name, w, &mut out),
            None => ok = false,
        }
    }
    if let Some(m) = registry.model(model) {
        for r in &q.required {
            match m.associations.get(&r.relationship) {
                Some(a) => {
                    out.insert(a.target.clone());
                    if let Some(j) = &a.join {
                        out.insert(join_tag(&j.table));
                    }
                    if let Some(w) = &r.where_ {
                        ok &= where_tags(registry, &a.target, w, &mut out);
                    }
                }
                None => ok = false,
            }
        }
    }
    if q.extra.is_some() {
        for m in registry.models.values() {
            for a in m.associations.values() {
                if let Some(j) = &a.join {
                    out.insert(join_tag(&j.table));
                }
            }
        }
    }
    if !ok {
        out = all_tags(registry);
    }
    add_side_tags(registry, &mut out);
    out.into_iter().collect()
}

/// The tag of a side table ([`crate::side`]): `side:<schema>.<table>`
/// (`side:<table>` unqualified).
pub fn side_tag(side: &crate::side::SideTable) -> String {
    match &side.schema {
        Some(s) => format!("side:{s}.{}", side.table),
        None => format!("side:{}", side.table),
    }
}

/// Every tagged model's side tables: a read of a model reads its sides, a
/// write of it may write them.
fn add_side_tags(registry: &crate::model::Registry, out: &mut std::collections::BTreeSet<String>) {
    let sides: Vec<String> = out
        .iter()
        .filter_map(|t| registry.model(t))
        .flat_map(|m| m.sides.values().map(side_tag))
        .collect();
    out.extend(sides);
}

/// The tags a write on `model` can change: the model and everything its
/// relationship verbs can reach (related models, join tables), transitively.
pub fn write_tags(registry: &crate::model::Registry, model: &str) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    let mut queue = vec![model.to_string()];
    while let Some(name) = queue.pop() {
        if !out.insert(name.clone()) {
            continue;
        }
        let Some(m) = registry.model(&name) else {
            continue;
        };
        for a in m.associations.values() {
            queue.push(a.target.clone());
            if let Some(t) = &a.through {
                if registry.model(t).is_some() {
                    queue.push(t.clone());
                }
            }
            if let Some(j) = &a.join {
                out.insert(join_tag(&j.table));
            }
        }
    }
    add_side_tags(registry, &mut out);
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn concurrent_reads_share_one_fetch() {
        let cache = ReadCache::new(CacheOptions::new(Arc::new(MemoryCacheStore::new(10))));
        let calls = AtomicUsize::new(0);
        let tags = vec!["Note".to_string()];
        let read = || {
            cache.read(
                "shape",
                &tags,
                Duration::from_secs(60),
                || async {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    Ok::<u64, ()>(7)
                },
                |n: &u64| Some(n.to_string()),
                |t| t.parse().ok(),
            )
        };
        let (a, b, c) = tokio::join!(read(), read(), read());
        assert_eq!((a, b, c), (Ok(7), Ok(7), Ok(7)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // stored: a later read does not fetch
        assert_eq!(read().await, Ok(7));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // invalidated: it does
        cache.invalidate(&tags).await;
        assert_eq!(read().await, Ok(7));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
