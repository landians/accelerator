use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use singleflight_async::SingleFlight;
use tokio::time;
use tokio::time::MissedTickBehavior;
use tracing::instrument;

use crate::backend::{
    InvalidationSubscriber, LocalBackend, RemoteBackend, StoredEntry, StoredValue,
};
use crate::config::{CacheConfig, CacheMode};
use crate::error::{CacheError, CacheResult};
use crate::loader::{MLoader, NoopLoader};
use crate::{local, remote};

/// Monotonic instance counter used to tag invalidation broadcasts so nodes skip self-echoes.
static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// Converts business key `K` to encoded storage key suffix.
pub type KeyConverter<K> = Arc<dyn Fn(&K) -> String + Send + Sync>;

/// Result of a cache-only lookup that distinguishes negative hits from misses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheLookup<V> {
    /// Fresh cache hit (`Some(v)` for a value, `None` for a cached negative entry).
    Hit(Option<V>),
    /// Cache miss with no fresh entry and no stale candidate.
    Miss,
    /// Expired local entry retained for stale fallback when a subsequent load fails.
    Stale(Option<V>),
}

/// Per-request read switches.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOptions {
    /// Allows stale return on load error when `stale_on_error` is enabled.
    pub allow_stale: bool,
    /// Skips loader even if cache misses.
    pub disable_load: bool,
}

/// Aggregated runtime metrics snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheMetricsSnapshot {
    /// Local cache hit count.
    pub local_hit: u64,
    /// Local cache miss count.
    pub local_miss: u64,
    /// Remote cache hit count.
    pub remote_hit: u64,
    /// Remote cache miss count.
    pub remote_miss: u64,
    /// Total load attempts.
    pub load_total: u64,
    /// Successful load count.
    pub load_success: u64,
    /// Timed-out load count.
    pub load_timeout: u64,
    /// Failed load count.
    pub load_error: u64,
    /// Returned stale value because fresh load failed.
    pub stale_fallback: u64,
    /// Refresh-ahead attempt count.
    pub refresh_attempts: u64,
    /// Refresh-ahead success count.
    pub refresh_success: u64,
    /// Refresh-ahead failure count.
    pub refresh_failures: u64,
    /// Invalidation publish attempts.
    pub invalidation_publish: u64,
    /// Invalidation publish failures.
    pub invalidation_publish_failures: u64,
    /// Invalidation events applied from subscriber.
    pub invalidation_receive: u64,
    /// Invalidation subscribe/consume failures.
    pub invalidation_receive_failures: u64,
}

/// Read-only runtime diagnostic snapshot for troubleshooting.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // Diagnostic snapshot exposes independent runtime readiness flags.
pub struct CacheDiagnosticSnapshot {
    /// Effective cache configuration.
    pub config: CacheConfig,
    /// Current runtime counters.
    pub metrics: CacheMetricsSnapshot,
    /// Whether local backend is wired.
    pub local_backend_ready: bool,
    /// Whether remote backend is wired.
    pub remote_backend_ready: bool,
    /// Whether loader is configured.
    pub loader_configured: bool,
    /// Whether invalidation listener has been started.
    pub invalidation_listener_started: bool,
    /// Invalidation channel when broadcast listener is applicable.
    pub invalidation_channel: Option<String>,
}

/// Atomic metrics storage used by the cache instance.
#[derive(Debug, Default)]
struct CacheMetrics {
    local_hit: AtomicU64,
    local_miss: AtomicU64,
    remote_hit: AtomicU64,
    remote_miss: AtomicU64,
    load_total: AtomicU64,
    load_success: AtomicU64,
    load_timeout: AtomicU64,
    load_error: AtomicU64,
    stale_fallback: AtomicU64,
    refresh_attempts: AtomicU64,
    refresh_success: AtomicU64,
    refresh_failures: AtomicU64,
    invalidation_publish: AtomicU64,
    invalidation_publish_failures: AtomicU64,
    invalidation_receive: AtomicU64,
    invalidation_receive_failures: AtomicU64,
}

impl CacheMetrics {
    /// Reads all atomic counters into a value snapshot.
    fn snapshot(&self) -> CacheMetricsSnapshot {
        CacheMetricsSnapshot {
            local_hit: self.local_hit.load(Ordering::Relaxed),
            local_miss: self.local_miss.load(Ordering::Relaxed),
            remote_hit: self.remote_hit.load(Ordering::Relaxed),
            remote_miss: self.remote_miss.load(Ordering::Relaxed),
            load_total: self.load_total.load(Ordering::Relaxed),
            load_success: self.load_success.load(Ordering::Relaxed),
            load_timeout: self.load_timeout.load(Ordering::Relaxed),
            load_error: self.load_error.load(Ordering::Relaxed),
            stale_fallback: self.stale_fallback.load(Ordering::Relaxed),
            refresh_attempts: self.refresh_attempts.load(Ordering::Relaxed),
            refresh_success: self.refresh_success.load(Ordering::Relaxed),
            refresh_failures: self.refresh_failures.load(Ordering::Relaxed),
            invalidation_publish: self.invalidation_publish.load(Ordering::Relaxed),
            invalidation_publish_failures: self
                .invalidation_publish_failures
                .load(Ordering::Relaxed),
            invalidation_receive: self.invalidation_receive.load(Ordering::Relaxed),
            invalidation_receive_failures: self
                .invalidation_receive_failures
                .load(Ordering::Relaxed),
        }
    }

    fn inc_local_hit(&self) {
        self.local_hit.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_local_miss(&self) {
        self.local_miss.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_remote_hit(&self) {
        self.remote_hit.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_remote_miss(&self) {
        self.remote_miss.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_load_total(&self) {
        self.load_total.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_load_success(&self) {
        self.load_success.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_load_timeout(&self) {
        self.load_timeout.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_load_error(&self) {
        self.load_error.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_stale_fallback(&self) {
        self.stale_fallback.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_refresh_attempt(&self) {
        self.refresh_attempts.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_refresh_success(&self) {
        self.refresh_success.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_refresh_failure(&self) {
        self.refresh_failures.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_invalidation_publish(&self) {
        self.invalidation_publish.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_invalidation_publish_failure(&self) {
        self.invalidation_publish_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    fn inc_invalidation_receive(&self) {
        self.invalidation_receive.fetch_add(1, Ordering::Relaxed);
    }

    fn inc_invalidation_receive_failure(&self) {
        self.invalidation_receive_failures
            .fetch_add(1, Ordering::Relaxed);
    }
}

/// Pub/Sub payload used for cross-node local cache invalidation.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct InvalidationMessage {
    /// Logical cache area.
    area: String,
    /// Encoded keys to invalidate.
    keys: Vec<String>,
    /// Publisher instance identifier used to skip self-echoes.
    #[serde(default)]
    origin: Option<u64>,
}

/// Multi-level cache with pluggable local/remote backends.
pub struct LevelCache<
    K,
    V,
    LD = NoopLoader,
    LB = local::MokaBackend<V>,
    RB = remote::RedisBackend<V>,
> where
    K: Clone + Eq + Hash + ToString + Send + Sync + 'static,
    V: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
    LD: MLoader<K, V> + Send + Sync + 'static,
    LB: LocalBackend<V>,
    RB: RemoteBackend<V>,
{
    /// Runtime cache configuration.
    pub(crate) config: Arc<CacheConfig>,
    /// Local in-memory backend (optional by mode).
    pub(crate) local: Option<LB>,
    /// Remote redis backend (optional by mode).
    pub(crate) remote: Option<RB>,
    /// Source-of-truth loader.
    pub(crate) loader: Option<Arc<LD>>,
    /// Business-key encoder.
    pub(crate) key_converter: KeyConverter<K>,
    /// Singleflight group for miss deduplication.
    singleflight: Arc<SingleFlight<String, CacheResult<Option<V>>>>,
    /// Runtime metrics.
    metrics: Arc<CacheMetrics>,
    /// Unique per-instance identifier for invalidation broadcast filtering.
    instance_id: u64,
    /// Marks whether invalidation listener has been started.
    invalidation_listener_started: AtomicBool,
    /// Join handle for invalidation listener background task.
    invalidation_listener_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl<K, V, LD, LB, RB> LevelCache<K, V, LD, LB, RB>
where
    K: Clone + Eq + Hash + ToString + Send + Sync + 'static,
    V: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
    LD: MLoader<K, V> + Send + Sync + 'static,
    LB: LocalBackend<V>,
    RB: RemoteBackend<V>,
{
    /// Creates a cache instance from builder-wired components.
    pub(crate) fn new(
        config: CacheConfig,
        local: Option<LB>,
        remote: Option<RB>,
        loader: Option<LD>,
        key_converter: KeyConverter<K>,
    ) -> Self {
        let cache = Self {
            config: Arc::new(config),
            local,
            remote,
            loader: loader.map(Arc::new),
            key_converter,
            singleflight: Arc::new(SingleFlight::new()),
            metrics: Arc::new(CacheMetrics::default()),
            instance_id: NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            invalidation_listener_started: AtomicBool::new(false),
            invalidation_listener_task: Mutex::new(None),
        };
        cache.start_invalidation_listener();
        cache
    }

    /// Returns cache configuration.
    pub fn config(&self) -> &CacheConfig {
        &self.config
    }

    /// Returns current metrics snapshot.
    pub fn metrics_snapshot(&self) -> CacheMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Returns a read-only runtime snapshot for diagnosis and debugging.
    pub fn diagnostic_snapshot(&self) -> CacheDiagnosticSnapshot {
        CacheDiagnosticSnapshot {
            config: (*self.config).clone(),
            metrics: self.metrics_snapshot(),
            local_backend_ready: self.local.is_some(),
            remote_backend_ready: self.remote.is_some(),
            loader_configured: self.loader.is_some(),
            invalidation_listener_started: self
                .invalidation_listener_started
                .load(Ordering::Acquire),
            invalidation_channel: self
                .should_start_invalidation_listener()
                .then(|| self.invalidation_channel()),
        }
    }

    /// Exports metrics as OpenTelemetry-friendly point list.
    pub fn otel_metric_points(&self) -> Vec<crate::observability::OtelMetricPoint> {
        crate::observability::to_otel_points(&self.config.area, &self.metrics_snapshot())
    }

    /// Reads one key from cache layers and falls back to loader on miss.
    #[instrument(name = "cache.get", skip_all, fields(area = %self.config.area))]
    pub async fn get(&self, key: &K, options: &ReadOptions) -> CacheResult<Option<V>> {
        self.start_invalidation_listener();
        let started = Instant::now();
        let encoded_key = self.encoded_key(key);

        let result = self.get_inner(key, &encoded_key, options).await;

        let result_tag = match &result {
            Ok(Some(_)) => "ok_some",
            Ok(None) => "ok_none",
            Err(_) => "error",
        };
        self.log_operation("get", started, result_tag, result.as_ref().err());
        result
    }

    async fn get_inner(
        &self,
        key: &K,
        encoded_key: &str,
        options: &ReadOptions,
    ) -> CacheResult<Option<V>> {
        let (local_hit, stale_candidate) = self.probe_local(encoded_key, *options).await?;
        if let Some(local_entry) = local_hit {
            let expire_at = local_entry.expire_at;
            let value = Self::entry_to_value(local_entry);
            self.refresh_ahead_if_needed(key, encoded_key, expire_at, *options);
            return Ok(value);
        }

        if let Some(value) = self
            .read_remote_value_and_backfill_local(encoded_key)
            .await?
        {
            return Ok(value);
        }

        if options.disable_load || self.loader.is_none() {
            return Ok(None);
        }

        match self.load_on_miss(key, encoded_key).await {
            Ok(value) => Ok(value),
            Err(err) => self.stale_fallback_or_error(err, stale_candidate, *options),
        }
    }

    /// Reads one key from cache layers without invoking the configured loader.
    ///
    /// Unlike `get`, this distinguishes a cached negative hit (`CacheLookup::Hit(None)`),
    /// a retained expired entry (`CacheLookup::Stale`), and a true miss (`CacheLookup::Miss`).
    #[instrument(name = "cache.lookup", skip_all, fields(area = %self.config.area))]
    pub async fn lookup(&self, key: &K, options: &ReadOptions) -> CacheResult<CacheLookup<V>> {
        self.start_invalidation_listener();
        let started = Instant::now();
        let encoded_key = self.encoded_key(key);

        let result = self.lookup_inner(key, &encoded_key, options).await;

        let result_tag = match &result {
            Ok(CacheLookup::Hit(_)) => "ok_hit",
            Ok(CacheLookup::Stale(_)) => "ok_stale",
            Ok(CacheLookup::Miss) => "ok_miss",
            Err(_) => "error",
        };
        self.log_operation("lookup", started, result_tag, result.as_ref().err());
        result
    }

    async fn lookup_inner(
        &self,
        key: &K,
        encoded_key: &str,
        options: &ReadOptions,
    ) -> CacheResult<CacheLookup<V>> {
        let (local_hit, stale_candidate) = self.probe_local(encoded_key, *options).await?;
        if let Some(local_entry) = local_hit {
            let expire_at = local_entry.expire_at;
            let value = Self::entry_to_value(local_entry);
            self.refresh_ahead_if_needed(key, encoded_key, expire_at, *options);
            return Ok(CacheLookup::Hit(value));
        }

        if let Some(value) = self
            .read_remote_value_and_backfill_local(encoded_key)
            .await?
        {
            return Ok(CacheLookup::Hit(value));
        }

        match stale_candidate {
            StaleCandidate::Present(value) => Ok(CacheLookup::Stale(value)),
            StaleCandidate::Missing => Ok(CacheLookup::Miss),
        }
    }

    /// Reads multiple keys from cache layers without invoking the configured loader.
    ///
    /// Distinguishes negative cache hits from misses and preserves stale candidates
    /// when `stale_on_error` and `options.allow_stale` are enabled.
    #[instrument(name = "cache.mlookup", skip_all, fields(area = %self.config.area, size = keys.len()))]
    pub async fn mlookup(
        &self,
        keys: &[K],
        options: &ReadOptions,
    ) -> CacheResult<HashMap<K, CacheLookup<V>>> {
        self.start_invalidation_listener();
        let started = Instant::now();
        let encoded_pairs = self.dedup_encoded_pairs(keys);

        let result = self.mlookup_inner(encoded_pairs, *options).await;

        let result_tag = match &result {
            Ok(values) if values.is_empty() => "ok_empty",
            Ok(_) => "ok",
            Err(_) => "error",
        };
        self.log_operation("mlookup", started, result_tag, result.as_ref().err());
        result
    }

    async fn mlookup_inner(
        &self,
        encoded_pairs: Vec<(K, String)>,
        options: ReadOptions,
    ) -> CacheResult<HashMap<K, CacheLookup<V>>> {
        let mut hit_values = HashMap::with_capacity(encoded_pairs.len());
        let mut stale_candidates = HashMap::new();
        let mut misses = self
            .fill_from_local(
                encoded_pairs,
                &mut hit_values,
                &mut stale_candidates,
                options,
            )
            .await?;
        misses = self
            .fill_from_remote_and_backfill_local(misses, &mut hit_values)
            .await?;

        let mut lookups = HashMap::with_capacity(hit_values.len() + misses.len());
        for (key, value) in hit_values {
            lookups.insert(key, CacheLookup::Hit(value));
        }
        for (key, _) in misses {
            let entry = match stale_candidates.remove(&key) {
                Some(stale) => CacheLookup::Stale(stale),
                None => CacheLookup::Miss,
            };
            lookups.insert(key, entry);
        }
        Ok(lookups)
    }

    /// Reads multiple keys and returns a per-key optional value map.
    #[instrument(name = "cache.mget", skip_all, fields(area = %self.config.area, size = keys.len()))]
    pub async fn mget(
        &self,
        keys: &[K],
        options: &ReadOptions,
    ) -> CacheResult<HashMap<K, Option<V>>> {
        self.start_invalidation_listener();
        let started = Instant::now();
        let encoded_pairs = self.dedup_encoded_pairs(keys);

        let result = self.mget_inner(encoded_pairs, *options).await;

        let result_tag = match &result {
            Ok(values) if values.is_empty() => "ok_empty",
            Ok(_) => "ok",
            Err(_) => "error",
        };
        self.log_operation("mget", started, result_tag, result.as_ref().err());
        result
    }

    async fn mget_inner(
        &self,
        encoded_pairs: Vec<(K, String)>,
        options: ReadOptions,
    ) -> CacheResult<HashMap<K, Option<V>>> {
        let mut values = HashMap::with_capacity(encoded_pairs.len());
        let mut stale_candidates = HashMap::new();
        let mut misses = self
            .fill_from_local(encoded_pairs, &mut values, &mut stale_candidates, options)
            .await?;
        misses = self
            .fill_from_remote_and_backfill_local(misses, &mut values)
            .await?;

        if misses.is_empty() || options.disable_load || self.loader.is_none() {
            Self::fill_none_for_misses(&mut values, misses);
            return Ok(values);
        }

        match self
            .load_misses_with_batch_loader(&misses, &mut values)
            .await
        {
            Ok(()) => Ok(values),
            Err(err) => {
                self.batch_stale_fallback_or_error(
                    err,
                    misses,
                    stale_candidates,
                    &mut values,
                    options,
                )?;
                Ok(values)
            }
        }
    }

    /// Writes one key to active cache layers.
    #[instrument(name = "cache.set", skip_all, fields(area = %self.config.area))]
    pub async fn set(&self, key: &K, value: Option<V>) -> CacheResult<()> {
        self.start_invalidation_listener();
        let started = Instant::now();
        let encoded_key = self.encoded_key(key);
        let result = async {
            self.write_by_mode(&encoded_key, value).await?;
            self.publish_invalidation_if_needed(vec![encoded_key])
                .await?;
            Ok(())
        }
        .await;
        self.log_operation("set", started, "done", result.as_ref().err());
        result
    }

    /// Writes multiple key/value entries to cache layers.
    #[instrument(name = "cache.mset", skip_all, fields(area = %self.config.area, size = entries.len()))]
    pub async fn mset(&self, entries: HashMap<K, Option<V>>) -> CacheResult<()> {
        self.start_invalidation_listener();
        let started = Instant::now();
        let result = async {
            let encoded_keys = self.batch_write_by_mode(entries).await?;
            self.publish_invalidation_if_needed(encoded_keys).await?;
            Ok(())
        }
        .await;

        self.log_operation("mset", started, "done", result.as_ref().err());
        result
    }

    /// Deletes one key from all active cache layers.
    #[instrument(name = "cache.del", skip_all, fields(area = %self.config.area))]
    pub async fn del(&self, key: &K) -> CacheResult<()> {
        self.start_invalidation_listener();
        let started = Instant::now();
        let encoded_key = self.encoded_key(key);

        let result = async {
            // Always clear L1 even if L2 fails so this node does not keep serving stale data.
            let remote_res = self.delete_remote_if_needed(&encoded_key).await;
            let local_res = self.delete_local_if_needed(&encoded_key).await;
            remote_res?;
            local_res?;
            self.publish_invalidation_if_needed(vec![encoded_key])
                .await?;
            Ok(())
        }
        .await;

        self.log_operation("del", started, "done", result.as_ref().err());
        result
    }

    /// Deletes multiple keys from all active cache layers.
    #[instrument(name = "cache.mdel", skip_all, fields(area = %self.config.area, size = keys.len()))]
    pub async fn mdel(&self, keys: &[K]) -> CacheResult<()> {
        self.start_invalidation_listener();
        let started = Instant::now();

        let encoded = keys
            .iter()
            .map(|key| self.encoded_key(key))
            .collect::<Vec<_>>();

        let result = async {
            if encoded.is_empty() {
                return Ok(());
            }

            let remote_res = self.batch_delete_remote_if_needed(&encoded).await;
            let local_res = self.batch_delete_local_if_needed(&encoded).await;
            remote_res?;
            local_res?;
            self.publish_invalidation_if_needed(encoded).await?;
            Ok(())
        }
        .await;

        self.log_operation("mdel", started, "done", result.as_ref().err());
        result
    }

    /// Preloads keys through normal read path in configurable chunks.
    #[instrument(name = "cache.warmup", skip_all, fields(area = %self.config.area, size = keys.len()))]
    pub async fn warmup(&self, keys: &[K]) -> CacheResult<usize> {
        self.start_invalidation_listener();
        let started = Instant::now();

        let result = async {
            if !self.config.warmup_enabled {
                return Ok(0);
            }
            if keys.is_empty() {
                return Ok(0);
            }

            let options = ReadOptions {
                allow_stale: false,
                disable_load: false,
            };

            let mut loaded = 0usize;
            for chunk in keys.chunks(self.config.warmup_batch_size) {
                let values = self.mget(chunk, &options).await?;
                loaded += values.values().filter(|value| value.is_some()).count();
            }
            Ok(loaded)
        }
        .await;

        let result_tag = match &result {
            Ok(loaded) if *loaded == 0 => "ok_zero",
            Ok(_) => "ok_loaded",
            Err(_) => "error",
        };
        self.log_operation("warmup", started, result_tag, result.as_ref().err());
        result
    }

    /// Encodes business key into namespaced storage key.
    fn encoded_key(&self, key: &K) -> String {
        format!("{}:{}", self.config.area, (self.key_converter)(key))
    }

    /// Deduplicates keys preserving first-seen order and pre-encodes them.
    fn dedup_encoded_pairs(&self, keys: &[K]) -> Vec<(K, String)> {
        let mut seen = HashSet::with_capacity(keys.len());
        let mut pairs = Vec::with_capacity(keys.len());
        for key in keys {
            if seen.insert(key.clone()) {
                pairs.push((key.clone(), self.encoded_key(key)));
            }
        }
        pairs
    }

    /// Emits standardized operation log for governance and troubleshooting.
    #[allow(clippy::cognitive_complexity)] // tracing macros expand into extra branches.
    fn log_operation(
        &self,
        op: &'static str,
        started: Instant,
        result: &'static str,
        error: Option<&CacheError>,
    ) {
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let error_kind = error.map_or("none", CacheError::kind);

        if let Some(error) = error {
            tracing::warn!(
                target: "accelerator::ops",
                area = %self.config.area,
                op,
                result,
                latency_ms,
                error_kind,
                error = %error,
                "cache operation completed",
            );
        } else {
            tracing::debug!(
                target: "accelerator::ops",
                area = %self.config.area,
                op,
                result,
                latency_ms,
                error_kind,
                "cache operation completed",
            );
        }
    }

    /// Returns whether local layer is active.
    fn mode_uses_local(&self) -> bool {
        matches!(self.config.mode, CacheMode::Local | CacheMode::Both)
    }

    /// Returns whether remote layer is active.
    fn mode_uses_remote(&self) -> bool {
        matches!(self.config.mode, CacheMode::Remote | CacheMode::Both)
    }

    /// Builds redis Pub/Sub channel name for invalidation.
    fn invalidation_channel(&self) -> String {
        format!("accelerator:invalidation:{}", self.config.area)
    }

    /// Checks whether invalidation subscriber should run.
    fn should_start_invalidation_listener(&self) -> bool {
        self.config.broadcast_invalidation
            && self.mode_uses_local()
            && self.mode_uses_remote()
            && self.local.is_some()
            && self.remote.is_some()
    }

    /// Lazily starts the invalidation listener exactly once.
    fn start_invalidation_listener(&self) {
        if !self.should_start_invalidation_listener() {
            return;
        }

        if self.invalidation_listener_started.load(Ordering::Acquire) {
            return;
        }

        let Some(local) = self.local.clone() else {
            return;
        };
        let Some(remote) = self.remote.clone() else {
            return;
        };

        if self
            .invalidation_listener_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let channel = self.invalidation_channel();
        let metrics = self.metrics.clone();
        let instance_id = self.instance_id;

        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.invalidation_listener_started
                .store(false, Ordering::Release);
            return;
        };
        let handle = runtime.spawn(async move {
            Self::run_invalidation_listener(local, remote, channel, metrics, instance_id).await;
        });

        let mut slot = self
            .invalidation_listener_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(handle);
    }

    /// Runs resilient redis subscription loop and applies local invalidations.
    async fn run_invalidation_listener(
        local: LB,
        remote: RB,
        channel: String,
        metrics: Arc<CacheMetrics>,
        instance_id: u64,
    ) {
        // Keep retrying so temporary redis failures can self-heal.
        let mut retry_tick = time::interval(Duration::from_secs(1));
        retry_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            let Ok(mut subscriber) = remote.subscribe(&channel).await else {
                metrics.inc_invalidation_receive_failure();
                retry_tick.tick().await;
                continue;
            };

            Self::drain_invalidation_messages(
                &local,
                &mut subscriber,
                metrics.as_ref(),
                instance_id,
            )
            .await;
            retry_tick.tick().await;
        }
    }

    async fn drain_invalidation_messages(
        local: &LB,
        subscriber: &mut RB::Subscriber,
        metrics: &CacheMetrics,
        instance_id: u64,
    ) {
        while let Some(payload_result) = subscriber.next_message().await {
            let Some(event) = Self::decode_invalidation_message(payload_result, metrics) else {
                continue;
            };

            if event.origin == Some(instance_id) || event.keys.is_empty() {
                continue;
            }

            if local.mdel(&event.keys).await.is_err() {
                metrics.inc_invalidation_receive_failure();
                continue;
            }
            metrics.inc_invalidation_receive();
        }
    }

    fn decode_invalidation_message(
        payload_result: CacheResult<String>,
        metrics: &CacheMetrics,
    ) -> Option<InvalidationMessage> {
        let Ok(payload) = payload_result else {
            metrics.inc_invalidation_receive_failure();
            return None;
        };

        let Ok(event) = serde_json::from_str::<InvalidationMessage>(&payload) else {
            metrics.inc_invalidation_receive_failure();
            return None;
        };

        Some(event)
    }

    /// Publishes invalidation events when configured.
    async fn publish_invalidation_if_needed(&self, keys: Vec<String>) -> CacheResult<()> {
        // Skip publish when feature off or no keys to broadcast.
        if !self.config.broadcast_invalidation || keys.is_empty() {
            return Ok(());
        }

        if !self.mode_uses_remote() {
            return Ok(());
        }

        let Some(remote) = self.remote.as_ref() else {
            return Ok(());
        };

        let payload = serde_json::to_string(&InvalidationMessage {
            area: self.config.area.clone(),
            keys,
            origin: Some(self.instance_id),
        })
        .map_err(|err| CacheError::Backend(format!("serialize invalidation failed: {err}")))?;

        self.metrics.inc_invalidation_publish();
        let channel = self.invalidation_channel();
        if let Err(err) = remote.publish(&channel, &payload).await {
            self.metrics.inc_invalidation_publish_failure();
            return Err(err);
        }

        Ok(())
    }

    /// Performs a single local lookup, retaining expired entries when stale fallback is allowed.
    async fn probe_local(
        &self,
        encoded_key: &str,
        options: ReadOptions,
    ) -> CacheResult<(Option<StoredEntry<V>>, StaleCandidate<V>)> {
        if !self.mode_uses_local() {
            return Ok((None, StaleCandidate::Missing));
        }
        let Some(local) = self.local.as_ref() else {
            return Ok((None, StaleCandidate::Missing));
        };

        if self.config.stale_on_error && options.allow_stale {
            return self.probe_local_preserving_stale(local, encoded_key).await;
        }

        let entry = local.get(encoded_key).await?;
        if entry.is_some() {
            self.metrics.inc_local_hit();
        } else {
            self.metrics.inc_local_miss();
        }
        Ok((entry, StaleCandidate::Missing))
    }

    async fn probe_local_preserving_stale(
        &self,
        local: &LB,
        encoded_key: &str,
    ) -> CacheResult<(Option<StoredEntry<V>>, StaleCandidate<V>)> {
        let Some(entry) = local.peek(encoded_key).await? else {
            self.metrics.inc_local_miss();
            return Ok((None, StaleCandidate::Missing));
        };

        if entry.is_expired() {
            self.metrics.inc_local_miss();
            return Ok((None, StaleCandidate::Present(Self::entry_to_value(entry))));
        }

        self.metrics.inc_local_hit();
        Ok((Some(entry), StaleCandidate::Missing))
    }

    /// Returns stale value on eligible errors, otherwise propagates original error.
    fn stale_fallback_or_error(
        &self,
        err: CacheError,
        stale_candidate: StaleCandidate<V>,
        options: ReadOptions,
    ) -> CacheResult<Option<V>> {
        if !(self.config.stale_on_error && options.allow_stale) {
            return Err(err);
        }

        let StaleCandidate::Present(value) = stale_candidate else {
            return Err(err);
        };

        self.metrics.inc_stale_fallback();
        Ok(value)
    }

    /// Triggers non-blocking background refresh-ahead when local value is close to expiration.
    fn refresh_ahead_if_needed(
        &self,
        key: &K,
        encoded_key: &str,
        expire_at: Instant,
        options: ReadOptions,
    ) {
        if !self.config.refresh_ahead || options.disable_load {
            return;
        }
        let Some(loader) = self.loader.clone() else {
            return;
        };

        let remain = expire_at.saturating_duration_since(Instant::now());
        if remain > self.config.refresh_ahead_window {
            return;
        }

        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let config = self.config.clone();
        let local = self.local.clone();
        let remote = self.remote.clone();
        let singleflight = self.singleflight.clone();
        let metrics = self.metrics.clone();
        let key = key.clone();
        let encoded_key = encoded_key.to_string();

        runtime.spawn(async move {
            metrics.inc_refresh_attempt();
            let ctx = DetachedLoadContext {
                config: &config,
                local: local.as_ref(),
                remote: remote.as_ref(),
                loader: loader.as_ref(),
                singleflight: &singleflight,
                metrics: &metrics,
            };
            let result = Self::load_on_miss_with(ctx, &key, &encoded_key).await;

            if result.is_ok() {
                metrics.inc_refresh_success();
            } else {
                metrics.inc_refresh_failure();
            }
        });
    }

    /// Reads one value from remote and backfills local layer when enabled.
    async fn read_remote_value_and_backfill_local(
        &self,
        encoded_key: &str,
    ) -> CacheResult<Option<Option<V>>> {
        if !self.mode_uses_remote() {
            return Ok(None);
        }

        let Some(remote) = self.remote.as_ref() else {
            return Ok(None);
        };

        let Some(entry) = remote.get(encoded_key).await? else {
            self.metrics.inc_remote_miss();
            return Ok(None);
        };

        self.metrics.inc_remote_hit();
        let value = Self::entry_to_value(entry);
        self.backfill_local_if_needed(encoded_key, value.clone())
            .await?;
        Ok(Some(value))
    }

    /// Backfills local cache only when local mode is active.
    async fn backfill_local_if_needed(
        &self,
        encoded_key: &str,
        value: Option<V>,
    ) -> CacheResult<()> {
        if !self.mode_uses_local() {
            return Ok(());
        }
        self.backfill_local(encoded_key, value).await
    }

    /// Deletes remote key only when remote mode is active.
    async fn delete_remote_if_needed(&self, encoded_key: &str) -> CacheResult<()> {
        if !self.mode_uses_remote() {
            return Ok(());
        }

        let Some(remote) = self.remote.as_ref() else {
            return Ok(());
        };

        remote.del(encoded_key).await
    }

    /// Deletes local key only when local mode is active.
    async fn delete_local_if_needed(&self, encoded_key: &str) -> CacheResult<()> {
        if !self.mode_uses_local() {
            return Ok(());
        }

        let Some(local) = self.local.as_ref() else {
            return Ok(());
        };

        local.del(encoded_key).await
    }

    /// Batch deletes remote keys only when remote mode is active.
    async fn batch_delete_remote_if_needed(&self, encoded_keys: &[String]) -> CacheResult<()> {
        if !self.mode_uses_remote() {
            return Ok(());
        }

        let Some(remote) = self.remote.as_ref() else {
            return Ok(());
        };

        remote.mdel(encoded_keys).await
    }

    /// Batch deletes local keys only when local mode is active.
    async fn batch_delete_local_if_needed(&self, encoded_keys: &[String]) -> CacheResult<()> {
        if !self.mode_uses_local() {
            return Ok(());
        }

        let Some(local) = self.local.as_ref() else {
            return Ok(());
        };

        local.mdel(encoded_keys).await
    }

    /// Fills result map from local layer and returns remaining misses.
    async fn fill_from_local(
        &self,
        encoded_pairs: Vec<(K, String)>,
        values: &mut HashMap<K, Option<V>>,
        stale_candidates: &mut HashMap<K, Option<V>>,
        options: ReadOptions,
    ) -> CacheResult<Vec<(K, String)>> {
        if !self.mode_uses_local() {
            return Ok(encoded_pairs);
        }

        let Some(local) = self.local.as_ref() else {
            return Ok(encoded_pairs);
        };

        if self.config.stale_on_error && options.allow_stale {
            return self
                .fill_from_local_preserving_stale(local, encoded_pairs, values, stale_candidates)
                .await;
        }

        let keys = encoded_pairs
            .iter()
            .map(|(_, encoded)| encoded.clone())
            .collect::<Vec<_>>();
        let mut local_values = local.mget(&keys).await?;

        let mut misses = Vec::new();
        for (key, encoded_key) in encoded_pairs {
            let Some(entry) = local_values.remove(&encoded_key).flatten() else {
                self.metrics.inc_local_miss();
                misses.push((key, encoded_key));
                continue;
            };

            self.metrics.inc_local_hit();
            let value = Self::entry_to_value(entry);
            values.insert(key, value);
        }

        Ok(misses)
    }

    async fn fill_from_local_preserving_stale(
        &self,
        local: &LB,
        encoded_pairs: Vec<(K, String)>,
        values: &mut HashMap<K, Option<V>>,
        stale_candidates: &mut HashMap<K, Option<V>>,
    ) -> CacheResult<Vec<(K, String)>> {
        let mut misses = Vec::new();
        for (key, encoded_key) in encoded_pairs {
            let Some(entry) = local.peek(&encoded_key).await? else {
                self.metrics.inc_local_miss();
                misses.push((key, encoded_key));
                continue;
            };

            if entry.is_expired() {
                self.metrics.inc_local_miss();
                stale_candidates.insert(key.clone(), Self::entry_to_value(entry));
                misses.push((key, encoded_key));
                continue;
            }

            self.metrics.inc_local_hit();
            values.insert(key, Self::entry_to_value(entry));
        }

        Ok(misses)
    }

    /// Fills misses from remote layer and backfills local for remote hits.
    async fn fill_from_remote_and_backfill_local(
        &self,
        misses: Vec<(K, String)>,
        values: &mut HashMap<K, Option<V>>,
    ) -> CacheResult<Vec<(K, String)>> {
        if misses.is_empty() || !self.mode_uses_remote() {
            return Ok(misses);
        }

        let Some(remote) = self.remote.as_ref() else {
            return Ok(misses);
        };
        let keys = misses
            .iter()
            .map(|(_, encoded)| encoded.clone())
            .collect::<Vec<_>>();
        let mut remote_values = remote.mget(&keys).await?;

        let can_backfill_local = self.mode_uses_local() && self.local.is_some();
        let mut backfill_entries = HashMap::new();
        let mut remained = Vec::new();

        for (key, encoded_key) in misses {
            let Some(entry) = remote_values.remove(&encoded_key).flatten() else {
                self.metrics.inc_remote_miss();
                remained.push((key, encoded_key));
                continue;
            };

            self.metrics.inc_remote_hit();
            let value = Self::entry_to_value(entry);
            values.insert(key, value.clone());

            if !can_backfill_local {
                continue;
            }

            let backfill_entry = Self::to_entry(
                &encoded_key,
                value,
                self.config.local_ttl,
                self.config.null_ttl,
                self.config.ttl_jitter_ratio,
            );
            backfill_entries.insert(encoded_key, backfill_entry);
        }

        if backfill_entries.is_empty() {
            return Ok(remained);
        }

        let Some(local) = self.local.as_ref() else {
            return Ok(remained);
        };
        local.mset(backfill_entries).await?;

        Ok(remained)
    }

    fn fill_none_for_misses(values: &mut HashMap<K, Option<V>>, misses: Vec<(K, String)>) {
        for (key, _) in misses {
            values.insert(key, None);
        }
    }

    /// Falls back to stale local values when all missed keys have retained stale candidates.
    fn batch_stale_fallback_or_error(
        &self,
        err: CacheError,
        misses: Vec<(K, String)>,
        mut stale_candidates: HashMap<K, Option<V>>,
        values: &mut HashMap<K, Option<V>>,
        options: ReadOptions,
    ) -> CacheResult<()> {
        if !(self.config.stale_on_error && options.allow_stale) {
            return Err(err);
        }

        if !misses
            .iter()
            .all(|(key, _)| stale_candidates.contains_key(key))
        {
            return Err(err);
        }

        for (key, _) in misses {
            if let Some(stale) = stale_candidates.remove(&key) {
                self.metrics.inc_stale_fallback();
                values.insert(key, stale);
            }
        }
        Ok(())
    }

    /// Loads missed keys through `MLoader::mload` and writes back via batch pipeline APIs.
    ///
    /// `mget` intentionally always uses this batched path to avoid per-key loader loops.
    async fn load_misses_with_batch_loader(
        &self,
        misses: &[(K, String)],
        values: &mut HashMap<K, Option<V>>,
    ) -> CacheResult<()> {
        let loader = self.configured_loader()?;
        let request_keys = misses
            .iter()
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();

        self.metrics.inc_load_total();
        let mut loaded_map = match self
            .call_loader_with_timeout(loader.mload(&request_keys))
            .await
        {
            Ok(map) => map,
            Err(err @ CacheError::Timeout(_)) => {
                self.metrics.inc_load_timeout();
                return Err(err);
            }
            Err(err) => {
                self.metrics.inc_load_error();
                return Err(err);
            }
        };
        self.metrics.inc_load_success();

        let mut writes = Vec::with_capacity(misses.len());
        for (key, encoded_key) in misses {
            let value = loaded_map.remove(key).unwrap_or(None);
            values.insert(key.clone(), value.clone());
            writes.push((encoded_key.clone(), value));
        }

        let _ = self.batch_write_encoded(writes).await?;
        Ok(())
    }

    /// Writes one entry into local cache.
    async fn backfill_local(&self, encoded_key: &str, value: Option<V>) -> CacheResult<()> {
        let Some(local) = self.local.as_ref() else {
            return Ok(());
        };

        let entry = self.new_entry(encoded_key, value, self.config.local_ttl);

        local.set(encoded_key, entry).await
    }

    /// Loads value on miss, optionally through singleflight deduplication.
    #[instrument(name = "cache.load", skip_all, fields(area = %self.config.area))]
    async fn load_on_miss(&self, key: &K, encoded_key: &str) -> CacheResult<Option<V>> {
        let loader = self.configured_loader()?;
        let ctx = DetachedLoadContext {
            config: &self.config,
            local: self.local.as_ref(),
            remote: self.remote.as_ref(),
            loader,
            singleflight: &self.singleflight,
            metrics: &self.metrics,
        };
        Self::load_on_miss_with(ctx, key, encoded_key).await
    }

    async fn load_on_miss_with(
        ctx: DetachedLoadContext<'_, V, LD, LB, RB>,
        key: &K,
        encoded_key: &str,
    ) -> CacheResult<Option<V>> {
        if !ctx.config.penetration_protect {
            return Self::load_and_write_with(ctx, key, encoded_key).await;
        }

        ctx.singleflight
            .work(encoded_key.to_string(), || async {
                Self::load_and_write_with(ctx, key, encoded_key).await
            })
            .await
    }

    /// Executes loader with timeout/metrics and writes result back to cache.
    async fn load_and_write_with(
        ctx: DetachedLoadContext<'_, V, LD, LB, RB>,
        key: &K,
        encoded_key: &str,
    ) -> CacheResult<Option<V>> {
        ctx.metrics.inc_load_total();
        let value =
            match Self::call_with_timeout(ctx.config.loader_timeout, ctx.loader.load(key)).await {
                Ok(value) => value,
                Err(err @ CacheError::Timeout(_)) => {
                    ctx.metrics.inc_load_timeout();
                    return Err(err);
                }
                Err(err) => {
                    ctx.metrics.inc_load_error();
                    return Err(err);
                }
            };

        ctx.metrics.inc_load_success();
        Self::write_by_mode_with(
            ctx.config,
            ctx.local,
            ctx.remote,
            encoded_key,
            value.clone(),
        )
        .await?;
        Ok(value)
    }

    fn configured_loader(&self) -> CacheResult<&LD> {
        self.loader
            .as_deref()
            .ok_or_else(|| CacheError::InvalidConfig("loader is not configured".to_string()))
    }

    async fn call_loader_with_timeout<T, Fut>(&self, future: Fut) -> CacheResult<T>
    where
        Fut: Future<Output = CacheResult<T>>,
    {
        Self::call_with_timeout(self.config.loader_timeout, future).await
    }

    async fn call_with_timeout<T, Fut>(timeout: Option<Duration>, future: Fut) -> CacheResult<T>
    where
        Fut: Future<Output = CacheResult<T>>,
    {
        if let Some(timeout) = timeout {
            return time::timeout(timeout, future)
                .await
                .map_err(|_| CacheError::Timeout("loader"))?;
        }

        future.await
    }

    /// Writes one key to cache backends according to configured mode.
    async fn write_by_mode(&self, encoded_key: &str, value: Option<V>) -> CacheResult<()> {
        Self::write_by_mode_with(
            &self.config,
            self.local.as_ref(),
            self.remote.as_ref(),
            encoded_key,
            value,
        )
        .await
    }

    async fn write_by_mode_with(
        config: &CacheConfig,
        local: Option<&LB>,
        remote: Option<&RB>,
        encoded_key: &str,
        value: Option<V>,
    ) -> CacheResult<()> {
        match config.mode {
            CacheMode::Local => Self::write_local(local, config, encoded_key, value).await,
            CacheMode::Remote => Self::write_remote(remote, config, encoded_key, value).await,
            CacheMode::Both => {
                Self::write_remote(remote, config, encoded_key, value.clone()).await?;
                Self::write_local(local, config, encoded_key, value).await
            }
        }
    }

    /// Writes multiple keys to cache backends through batch APIs and returns encoded keys.
    async fn batch_write_by_mode(
        &self,
        entries: HashMap<K, Option<V>>,
    ) -> CacheResult<Vec<String>> {
        let encoded_entries = entries
            .into_iter()
            .map(|(key, value)| (self.encoded_key(&key), value))
            .collect::<Vec<_>>();
        self.batch_write_encoded(encoded_entries).await
    }

    async fn batch_write_encoded(
        &self,
        entries: Vec<(String, Option<V>)>,
    ) -> CacheResult<Vec<String>> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }

        let use_local = self.mode_uses_local() && self.local.is_some();
        let use_remote = self.mode_uses_remote() && self.remote.is_some();
        let encoded_keys = entries
            .iter()
            .map(|(encoded_key, _)| encoded_key.clone())
            .collect::<Vec<_>>();
        let (local_entries, remote_entries, delete_keys) =
            self.partition_batch_entries(entries, use_local, use_remote);

        if use_remote && let Some(remote) = self.remote.as_ref() {
            if !remote_entries.is_empty() {
                remote.mset(remote_entries).await?;
            }
            if !delete_keys.is_empty() {
                remote.mdel(&delete_keys).await?;
            }
        }

        if use_local && let Some(local) = self.local.as_ref() {
            if !local_entries.is_empty() {
                local.mset(local_entries).await?;
            }
            if !delete_keys.is_empty() {
                local.mdel(&delete_keys).await?;
            }
        }

        Ok(encoded_keys)
    }

    #[allow(clippy::type_complexity)]
    fn partition_batch_entries(
        &self,
        entries: Vec<(String, Option<V>)>,
        use_local: bool,
        use_remote: bool,
    ) -> (
        HashMap<String, StoredEntry<V>>,
        HashMap<String, StoredEntry<V>>,
        Vec<String>,
    ) {
        let mut local_entries = HashMap::with_capacity(entries.len());
        let mut remote_entries = HashMap::with_capacity(entries.len());
        let mut delete_keys = Vec::new();

        for (encoded_key, value) in entries {
            if value.is_none() && !self.config.cache_null_value {
                delete_keys.push(encoded_key);
                continue;
            }

            if use_local && use_remote {
                let local_entry =
                    self.new_entry(&encoded_key, value.clone(), self.config.local_ttl);
                let remote_entry = self.new_entry(&encoded_key, value, self.config.remote_ttl);
                local_entries.insert(encoded_key.clone(), local_entry);
                remote_entries.insert(encoded_key, remote_entry);
            } else if use_local {
                let entry = self.new_entry(&encoded_key, value, self.config.local_ttl);
                local_entries.insert(encoded_key, entry);
            } else if use_remote {
                let entry = self.new_entry(&encoded_key, value, self.config.remote_ttl);
                remote_entries.insert(encoded_key, entry);
            }
        }

        (local_entries, remote_entries, delete_keys)
    }

    /// Writes one key into local backend with ttl/null policy.
    async fn write_local(
        local: Option<&LB>,
        config: &CacheConfig,
        encoded_key: &str,
        value: Option<V>,
    ) -> CacheResult<()> {
        let Some(local) = local else {
            return Ok(());
        };

        if value.is_none() && !config.cache_null_value {
            return local.del(encoded_key).await;
        }

        let entry = Self::to_entry(
            encoded_key,
            value,
            config.local_ttl,
            config.null_ttl,
            config.ttl_jitter_ratio,
        );
        local.set(encoded_key, entry).await
    }

    /// Writes one key into remote backend with ttl/null policy.
    async fn write_remote(
        remote: Option<&RB>,
        config: &CacheConfig,
        encoded_key: &str,
        value: Option<V>,
    ) -> CacheResult<()> {
        let Some(remote) = remote else {
            return Ok(());
        };

        if value.is_none() && !config.cache_null_value {
            return remote.del(encoded_key).await;
        }

        let entry = Self::to_entry(
            encoded_key,
            value,
            config.remote_ttl,
            config.null_ttl,
            config.ttl_jitter_ratio,
        );
        remote.set(encoded_key, entry).await
    }

    /// Converts stored entry payload into user-facing optional value.
    fn entry_to_value(entry: StoredEntry<V>) -> Option<V> {
        match entry.value {
            StoredValue::Value(value) => Some(value),
            StoredValue::Null => None,
        }
    }

    /// Builds a new entry using cache-level ttl and jitter policy.
    fn new_entry(
        &self,
        encoded_key: &str,
        value: Option<V>,
        ttl_for_value: Duration,
    ) -> StoredEntry<V> {
        Self::to_entry(
            encoded_key,
            value,
            ttl_for_value,
            self.config.null_ttl,
            self.config.ttl_jitter_ratio,
        )
    }

    /// Applies deterministic key-based ttl jitter to reduce avalanche risk.
    fn jitter_ttl(encoded_key: &str, base_ttl: Duration, ratio: Option<f64>) -> Duration {
        let Some(ratio) = ratio else {
            return base_ttl;
        };

        if !(0.0..=1.0).contains(&ratio) || ratio == 0.0 {
            return base_ttl;
        }

        let base_ms = u64::try_from(base_ttl.as_millis().max(1)).unwrap_or(u64::MAX);
        let max_jitter = compute_max_jitter_ms(base_ms, ratio);
        if max_jitter == 0 {
            return base_ttl;
        }

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        encoded_key.hash(&mut hasher);
        let range = u128::from(max_jitter).saturating_mul(2).saturating_add(1);
        let slot = u128::from(hasher.finish()) % range;

        let jittered_ms = u128::from(base_ms)
            .saturating_add(slot)
            .saturating_sub(u128::from(max_jitter))
            .max(1);
        let capped_ms = u64::try_from(jittered_ms).unwrap_or(u64::MAX);
        Duration::from_millis(capped_ms)
    }

    /// Converts optional value into a stored entry with proper ttl.
    fn to_entry(
        encoded_key: &str,
        value: Option<V>,
        ttl_for_value: Duration,
        ttl_for_null: Duration,
        jitter_ratio: Option<f64>,
    ) -> StoredEntry<V> {
        let ttl = if value.is_some() {
            ttl_for_value
        } else {
            ttl_for_null
        };
        let ttl = Self::jitter_ttl(encoded_key, ttl, jitter_ratio);

        StoredEntry {
            value: match value {
                Some(v) => StoredValue::Value(v),
                None => StoredValue::Null,
            },
            expire_at: Instant::now() + ttl,
        }
    }
}

impl<K, V, LD, LB, RB> Drop for LevelCache<K, V, LD, LB, RB>
where
    K: Clone + Eq + Hash + ToString + Send + Sync + 'static,
    V: Clone + Serialize + DeserializeOwned + Send + Sync + 'static,
    LD: MLoader<K, V> + Send + Sync + 'static,
    LB: LocalBackend<V>,
    RB: RemoteBackend<V>,
{
    /// Aborts background invalidation task when cache instance is dropped.
    fn drop(&mut self) {
        if let Ok(slot) = self.invalidation_listener_task.get_mut()
            && let Some(task) = slot.take()
        {
            task.abort();
        }
    }
}

struct DetachedLoadContext<'a, V, LD, LB, RB> {
    config: &'a CacheConfig,
    local: Option<&'a LB>,
    remote: Option<&'a RB>,
    loader: &'a LD,
    singleflight: &'a SingleFlight<String, CacheResult<Option<V>>>,
    metrics: &'a CacheMetrics,
}

enum StaleCandidate<V> {
    Missing,
    Present(Option<V>),
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn compute_max_jitter_ms(base_ms: u64, ratio: f64) -> u64 {
    // ratio is validated in (0.0, 1.0], so product is non-negative and <= base_ms.
    ((base_ms as f64) * ratio).round() as u64
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use futures_util::future::join_all;

    use crate::builder::LevelCacheBuilder;
    use crate::cache::ReadOptions;
    use crate::config::CacheMode;
    use crate::loader::{Loader, MLoader};
    use crate::local;

    type TestBuilder = LevelCacheBuilder<u64, String>;

    fn test_cache_builder() -> TestBuilder {
        let local_backend = local::moka::<String>().max_capacity(1024).build().unwrap();

        LevelCacheBuilder::<u64, String>::new()
            .area("test")
            .mode(CacheMode::Local)
            .local(local_backend)
            .local_ttl(Duration::from_secs(60))
            .remote_ttl(Duration::from_secs(120))
            .null_ttl(Duration::from_secs(10))
    }

    async fn counting_load_value(
        loads: Arc<AtomicUsize>,
        value: Option<String>,
        delay: Option<Duration>,
    ) -> crate::error::CacheResult<Option<String>> {
        loads.fetch_add(1, Ordering::SeqCst);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        Ok(value)
    }

    fn counting_refresh_value(
        loads: &AtomicUsize,
        key: u64,
    ) -> std::future::Ready<crate::error::CacheResult<Option<String>>> {
        let call = loads.fetch_add(1, Ordering::SeqCst) + 1;
        std::future::ready(Ok(Some(format!("refreshed-{key}-{call}"))))
    }

    async fn read_key<LD>(
        cache: Arc<crate::cache::LevelCache<u64, String, LD>>,
        key: u64,
    ) -> crate::error::CacheResult<Option<String>>
    where
        LD: MLoader<u64, String> + Send + Sync + 'static,
    {
        cache.get(&key, &ReadOptions::default()).await
    }

    #[derive(Clone, Default)]
    struct CountingBatchLoader {
        load_calls: Arc<AtomicUsize>,
        mload_calls: Arc<AtomicUsize>,
    }

    impl CountingBatchLoader {
        fn load_calls(&self) -> usize {
            self.load_calls.load(Ordering::SeqCst)
        }

        fn mload_calls(&self) -> usize {
            self.mload_calls.load(Ordering::SeqCst)
        }
    }

    impl Loader<u64, String> for CountingBatchLoader {
        fn load(
            &self,
            key: &u64,
        ) -> impl Future<Output = crate::error::CacheResult<Option<String>>> + Send {
            self.load_calls.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(Some(format!("single-{key}"))))
        }
    }

    impl MLoader<u64, String> for CountingBatchLoader {
        fn mload(
            &self,
            keys: &[u64],
        ) -> impl Future<Output = crate::error::CacheResult<HashMap<u64, Option<String>>>> + Send
        {
            self.mload_calls.fetch_add(1, Ordering::SeqCst);
            let mut values = HashMap::with_capacity(keys.len());
            for key in keys {
                values.insert(*key, Some(format!("batch-{key}")));
            }
            std::future::ready(Ok(values))
        }
    }

    #[tokio::test]
    async fn get_hits_local_directly() {
        let cache = test_cache_builder().build().unwrap();
        cache.set(&1, Some("alpha".to_string())).await.unwrap();

        let value = cache.get(&1, &ReadOptions::default()).await.unwrap();
        assert_eq!(value, Some("alpha".to_string()));
    }

    #[tokio::test]
    async fn miss_without_loader_returns_none() {
        let cache = test_cache_builder().build().unwrap();
        let value = cache.get(&999, &ReadOptions::default()).await.unwrap();
        assert_eq!(value, None);
    }

    #[tokio::test]
    async fn loader_runs_and_persists_data() {
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_for_loader = loads.clone();
        let cache = test_cache_builder()
            .loader_fn(move |key: u64| {
                counting_load_value(loads_for_loader.clone(), Some(format!("user-{key}")), None)
            })
            .build()
            .unwrap();

        let first = cache.get(&7, &ReadOptions::default()).await.unwrap();
        let second = cache.get(&7, &ReadOptions::default()).await.unwrap();

        assert_eq!(first, Some("user-7".to_string()));
        assert_eq!(second, Some("user-7".to_string()));
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn null_cache_prevents_repeated_loads() {
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_for_loader = loads.clone();
        let cache = test_cache_builder()
            .loader_fn(move |_key: u64| counting_load_value(loads_for_loader.clone(), None, None))
            .build()
            .unwrap();

        let a = cache.get(&8, &ReadOptions::default()).await.unwrap();
        let b = cache.get(&8, &ReadOptions::default()).await.unwrap();

        assert_eq!(a, None);
        assert_eq!(b, None);
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn disable_load_option_skips_loader() {
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_for_loader = loads.clone();
        let cache = test_cache_builder()
            .loader_fn(move |_key: u64| {
                counting_load_value(
                    loads_for_loader.clone(),
                    Some("will-not-run".to_string()),
                    None,
                )
            })
            .build()
            .unwrap();

        let value = cache
            .get(
                &55,
                &ReadOptions {
                    allow_stale: false,
                    disable_load: true,
                },
            )
            .await
            .unwrap();

        assert_eq!(value, None);
        assert_eq!(loads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn singleflight_deduplicates_concurrent_misses() {
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_for_loader = loads.clone();
        let cache = Arc::new(
            test_cache_builder()
                .loader_fn(move |key: u64| {
                    counting_load_value(
                        loads_for_loader.clone(),
                        Some(format!("key-{key}")),
                        Some(Duration::from_millis(25)),
                    )
                })
                .build()
                .unwrap(),
        );

        let mut tasks = Vec::with_capacity(32);
        for _ in 0..32 {
            let cache = cache.clone();
            tasks.push(tokio::spawn(read_key(cache, 9)));
        }

        let all = join_all(tasks).await;
        for result in all {
            let value = result.unwrap().unwrap();
            assert_eq!(value, Some("key-9".to_string()));
        }

        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mget_returns_values_for_all_requested_keys() {
        let cache = test_cache_builder().build().unwrap();
        cache.set(&1, Some("one".to_string())).await.unwrap();
        cache.set(&2, Some("two".to_string())).await.unwrap();

        let values = cache
            .mget(&[1, 2, 3], &ReadOptions::default())
            .await
            .unwrap();

        assert_eq!(values.len(), 3);
        assert_eq!(values.get(&1).cloned().flatten(), Some("one".to_string()));
        assert_eq!(values.get(&2).cloned().flatten(), Some("two".to_string()));
        assert_eq!(values.get(&3).cloned().flatten(), None);
    }

    #[tokio::test]
    async fn mget_multiple_misses_use_mloader_when_penetration_protect_enabled() {
        let loader = CountingBatchLoader::default();
        let cache = test_cache_builder()
            .penetration_protect(true)
            .loader(loader.clone())
            .build()
            .unwrap();

        let values = cache
            .mget(&[101, 102, 103], &ReadOptions::default())
            .await
            .unwrap();

        assert_eq!(
            values.get(&101).cloned().flatten(),
            Some("batch-101".to_string())
        );
        assert_eq!(
            values.get(&102).cloned().flatten(),
            Some("batch-102".to_string())
        );
        assert_eq!(
            values.get(&103).cloned().flatten(),
            Some("batch-103".to_string())
        );
        assert_eq!(loader.load_calls(), 0);
        assert_eq!(loader.mload_calls(), 1);
    }

    #[tokio::test]
    async fn del_and_mdel_clear_entries() {
        let cache = test_cache_builder().build().unwrap();
        cache.set(&1, Some("one".to_string())).await.unwrap();
        cache.set(&2, Some("two".to_string())).await.unwrap();

        cache.del(&1).await.unwrap();
        assert_eq!(cache.get(&1, &ReadOptions::default()).await.unwrap(), None);

        cache.mdel(&[2]).await.unwrap();
        assert_eq!(cache.get(&2, &ReadOptions::default()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn loader_timeout_is_reported() {
        let cache = test_cache_builder()
            .loader_timeout(Duration::from_millis(10))
            .loader_fn(|_key: u64| async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Ok(Some("late".to_string()))
            })
            .build()
            .unwrap();

        let err = cache.get(&1, &ReadOptions::default()).await.unwrap_err();
        assert!(matches!(err, crate::error::CacheError::Timeout("loader")));
        let metrics = cache.metrics_snapshot();
        assert_eq!(metrics.load_total, 1);
        assert_eq!(metrics.load_timeout, 1);
    }

    #[tokio::test]
    async fn ttl_jitter_spreads_expire_time() {
        let local_backend = local::moka::<String>().build().unwrap();
        let cache = LevelCacheBuilder::<u64, String>::new()
            .area("test")
            .mode(CacheMode::Local)
            .local(local_backend.clone())
            .local_ttl(Duration::from_secs(1))
            .null_ttl(Duration::from_secs(1))
            .ttl_jitter_ratio(0.5)
            .build()
            .unwrap();

        cache.set(&11, Some("a".to_string())).await.unwrap();
        cache.set(&22, Some("b".to_string())).await.unwrap();

        let now = Instant::now();
        let e1 = local_backend.get("test:11").await.unwrap().unwrap();
        let e2 = local_backend.get("test:22").await.unwrap().unwrap();
        let r1_ms = e1.expire_at.saturating_duration_since(now).as_millis();
        let r2_ms = e2.expire_at.saturating_duration_since(now).as_millis();

        assert!((300..=1600).contains(&r1_ms));
        assert!((300..=1600).contains(&r2_ms));
        assert_ne!(e1.expire_at, e2.expire_at);
    }

    #[tokio::test]
    async fn metrics_snapshot_tracks_hits_misses_and_loads() {
        let cache = test_cache_builder()
            .loader_fn(|key: u64| async move { Ok(Some(format!("v-{key}"))) })
            .build()
            .unwrap();

        let _ = cache.get(&1, &ReadOptions::default()).await.unwrap();
        let _ = cache.get(&1, &ReadOptions::default()).await.unwrap();
        let _ = cache
            .get(
                &2,
                &ReadOptions {
                    allow_stale: false,
                    disable_load: true,
                },
            )
            .await
            .unwrap();

        let metrics = cache.metrics_snapshot();
        assert!(metrics.local_hit >= 1);
        assert!(metrics.local_miss >= 2);
        assert_eq!(metrics.load_total, 1);
        assert_eq!(metrics.load_success, 1);
        assert_eq!(metrics.load_timeout, 0);
    }

    #[tokio::test]
    async fn metrics_snapshot_tracks_loader_errors() {
        let cache = test_cache_builder()
            .loader_fn(|_key: u64| async move {
                Err(crate::error::CacheError::Loader("boom".to_string()))
            })
            .build()
            .unwrap();

        let err = cache.get(&10, &ReadOptions::default()).await.unwrap_err();
        assert!(matches!(err, crate::error::CacheError::Loader(_)));

        let metrics = cache.metrics_snapshot();
        assert_eq!(metrics.load_total, 1);
        assert_eq!(metrics.load_error, 1);
        assert_eq!(metrics.load_success, 0);
    }

    #[tokio::test]
    async fn diagnostic_snapshot_contains_effective_config_and_flags() {
        let cache = test_cache_builder()
            .area("diag-area")
            .broadcast_invalidation(true)
            .loader_fn(|key: u64| async move { Ok(Some(format!("v-{key}"))) })
            .build()
            .unwrap();

        let _ = cache.get(&100, &ReadOptions::default()).await.unwrap();
        let snapshot = cache.diagnostic_snapshot();

        assert_eq!(snapshot.config.area, "diag-area");
        assert!(snapshot.loader_configured);
        assert!(snapshot.local_backend_ready);
        assert!(!snapshot.remote_backend_ready);
        assert!(!snapshot.invalidation_listener_started);
        assert!(snapshot.invalidation_channel.is_none());
        assert_eq!(snapshot.metrics.load_success, 1);
    }

    #[tokio::test]
    async fn metrics_export_helpers_include_area_label() {
        let cache = test_cache_builder().area("metric-area").build().unwrap();
        cache.set(&9, Some("v9".to_string())).await.unwrap();
        let _ = cache.get(&9, &ReadOptions::default()).await.unwrap();

        let otel_points = cache.otel_metric_points();
        assert_eq!(otel_points.len(), 16);
        assert!(
            otel_points
                .iter()
                .all(|point| { point.attributes == vec![("area", "metric-area".to_string())] })
        );
    }

    #[tokio::test]
    async fn warm_up_preloads_values_with_loader() {
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_for_loader = loads.clone();
        let cache = test_cache_builder()
            .warmup_enabled(true)
            .warmup_batch_size(2)
            .loader_fn(move |key: u64| {
                counting_load_value(loads_for_loader.clone(), Some(format!("warm-{key}")), None)
            })
            .build()
            .unwrap();

        let loaded = cache.warmup(&[11, 12, 13]).await.unwrap();
        assert_eq!(loaded, 3);
        assert_eq!(loads.load(Ordering::SeqCst), 3);

        let values = cache
            .mget(&[11, 12, 13], &ReadOptions::default())
            .await
            .unwrap();
        assert_eq!(
            values.get(&11).cloned().flatten(),
            Some("warm-11".to_string())
        );
        assert_eq!(
            values.get(&12).cloned().flatten(),
            Some("warm-12".to_string())
        );
        assert_eq!(
            values.get(&13).cloned().flatten(),
            Some("warm-13".to_string())
        );
    }

    #[tokio::test]
    async fn warmup_is_noop_when_disabled() {
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_for_loader = loads.clone();
        let cache = test_cache_builder()
            .warmup_enabled(false)
            .loader_fn(move |key: u64| {
                counting_load_value(loads_for_loader.clone(), Some(format!("warm-{key}")), None)
            })
            .build()
            .unwrap();

        let loaded = cache.warmup(&[1, 2, 3]).await.unwrap();
        assert_eq!(loaded, 0);
        assert_eq!(loads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stale_fallback_returns_last_local_value() {
        let cache = test_cache_builder()
            .local_ttl(Duration::from_millis(30))
            .stale_on_error(true)
            .loader_fn(|_key: u64| async move {
                Err(crate::error::CacheError::Loader("db down".to_string()))
            })
            .build()
            .unwrap();

        cache
            .set(&77, Some("stale-value".to_string()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        let value = cache
            .get(
                &77,
                &ReadOptions {
                    allow_stale: true,
                    disable_load: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(value, Some("stale-value".to_string()));

        // Subsequent requests during the outage must still receive the retained stale entry.
        let second = cache
            .get(
                &77,
                &ReadOptions {
                    allow_stale: true,
                    disable_load: false,
                },
            )
            .await
            .unwrap();
        assert_eq!(second, Some("stale-value".to_string()));

        let metrics = cache.metrics_snapshot();
        assert_eq!(metrics.stale_fallback, 2);
    }

    #[tokio::test]
    async fn refresh_ahead_updates_cached_value_before_expire() {
        let loads = Arc::new(AtomicUsize::new(0));
        let loads_for_loader = loads.clone();
        let cache = test_cache_builder()
            .local_ttl(Duration::from_millis(120))
            .refresh_ahead(true)
            .refresh_ahead_window(Duration::from_millis(30))
            .loader_fn(move |key: u64| counting_refresh_value(&loads_for_loader, key))
            .build()
            .unwrap();

        cache.set(&9, Some("seed".to_string())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(95)).await;

        let first = cache.get(&9, &ReadOptions::default()).await.unwrap();
        assert_eq!(first, Some("seed".to_string()));

        // Refresh-ahead runs asynchronously; allow the background task to complete.
        tokio::time::sleep(Duration::from_millis(20)).await;

        let second = cache.get(&9, &ReadOptions::default()).await.unwrap();
        assert_eq!(second, Some("refreshed-9-1".to_string()));
        assert_eq!(loads.load(Ordering::SeqCst), 1);

        let metrics = cache.metrics_snapshot();
        assert_eq!(metrics.refresh_attempts, 1);
        assert_eq!(metrics.refresh_success, 1);
        assert_eq!(metrics.refresh_failures, 0);
    }

    #[tokio::test]
    async fn mget_deduplicates_keys_and_tracks_batch_load_metrics() {
        let loader = CountingBatchLoader::default();
        let cache = test_cache_builder().loader(loader.clone()).build().unwrap();

        let values = cache
            .mget(&[10, 10, 20, 10], &ReadOptions::default())
            .await
            .unwrap();

        assert_eq!(values.len(), 2);
        assert_eq!(
            values.get(&10).cloned().flatten(),
            Some("batch-10".to_string())
        );
        assert_eq!(
            values.get(&20).cloned().flatten(),
            Some("batch-20".to_string())
        );
        assert_eq!(loader.mload_calls(), 1);

        let metrics = cache.metrics_snapshot();
        assert_eq!(metrics.local_miss, 2);
        assert_eq!(metrics.load_total, 1);
        assert_eq!(metrics.load_success, 1);
    }

    #[tokio::test]
    async fn mget_falls_back_to_stale_on_loader_error() {
        let cache = test_cache_builder()
            .local_ttl(Duration::from_millis(30))
            .stale_on_error(true)
            .loader_fn(|_key: u64| async move {
                Err(crate::error::CacheError::Loader("db down".to_string()))
            })
            .build()
            .unwrap();

        cache.set(&1, Some("stale-1".to_string())).await.unwrap();
        cache.set(&2, Some("stale-2".to_string())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        let values = cache
            .mget(
                &[1, 2],
                &ReadOptions {
                    allow_stale: true,
                    disable_load: false,
                },
            )
            .await
            .unwrap();

        assert_eq!(
            values.get(&1).cloned().flatten(),
            Some("stale-1".to_string())
        );
        assert_eq!(
            values.get(&2).cloned().flatten(),
            Some("stale-2".to_string())
        );
        assert_eq!(cache.metrics_snapshot().stale_fallback, 2);
    }
}
