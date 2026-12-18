//! Runtime-level metrics (aggregate across all boxes).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Storage for runtime-wide metrics.
///
/// Stored in `RuntimeState`, shared across all operations.
/// Counters are monotonic (never decrease), while `warm_pool_size` is an
/// instantaneous gauge reflecting the current number of idle warm VMs.
#[derive(Clone, Default)]
pub struct RuntimeMetricsStorage {
    /// Total boxes created since runtime startup
    pub(crate) boxes_created: Arc<AtomicU64>,
    /// Total boxes that failed to start
    pub(crate) boxes_failed: Arc<AtomicU64>,
    /// Total boxes stopped (explicitly or via shutdown)
    pub(crate) boxes_stopped: Arc<AtomicU64>,
    /// Total commands executed across all boxes
    pub(crate) total_commands: Arc<AtomicU64>,
    /// Total command execution errors across all boxes
    pub(crate) total_exec_errors: Arc<AtomicU64>,
    /// Total warm pool hits (claimed warm VM admitted to Stage 2)
    pub(crate) warm_pool_hits: Arc<AtomicU64>,
    /// Total warm pool misses (eligible box fell back to cold boot due to empty/unhealthy pool)
    pub(crate) warm_pool_misses: Arc<AtomicU64>,
    /// Total warm pool fallbacks (ineligible box bypassed warm pool)
    pub(crate) warm_pool_fallbacks: Arc<AtomicU64>,
    /// Current number of idle warm VMs in the pool (instantaneous gauge)
    pub(crate) warm_pool_size: Arc<AtomicU64>,
    /// Total warm VMs evicted (LRU, TTL, health check failure, or drain)
    pub(crate) warm_pool_evictions: Arc<AtomicU64>,
}

impl RuntimeMetricsStorage {
    /// Create new runtime metrics storage.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record_warm_pool_hit(&self) {
        self.warm_pool_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_warm_pool_miss(&self) {
        self.warm_pool_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_warm_pool_fallback(&self) {
        self.warm_pool_fallbacks.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn set_warm_pool_size(&self, size: u64) {
        self.warm_pool_size.store(size, Ordering::Relaxed);
    }

    pub(crate) fn record_warm_pool_evictions(&self, count: u64) {
        if count > 0 {
            self.warm_pool_evictions.fetch_add(count, Ordering::Relaxed);
        }
    }
}

/// Handle for querying runtime-wide metrics.
///
/// Cloneable, lightweight handle (only Arc pointers).
/// Counters are monotonic and never reset; `warm_pool_size` is an
/// instantaneous gauge of currently idle warm VMs.
#[derive(Clone)]
pub struct RuntimeMetrics {
    storage: RuntimeMetricsStorage,
}

impl RuntimeMetrics {
    /// Create new handle from storage.
    pub(crate) fn new(storage: RuntimeMetricsStorage) -> Self {
        Self { storage }
    }

    /// Total number of boxes created since runtime startup.
    ///
    /// Incremented when `BoxliteRuntime::create()` is called.
    /// Never decreases (monotonic counter).
    pub fn boxes_created_total(&self) -> u64 {
        self.storage.boxes_created.load(Ordering::Relaxed)
    }

    /// Total number of boxes that failed to start.
    ///
    /// Incremented when box creation or initialization fails.
    /// Never decreases (monotonic counter).
    pub fn boxes_failed_total(&self) -> u64 {
        self.storage.boxes_failed.load(Ordering::Relaxed)
    }

    /// Total number of boxes that have been stopped.
    ///
    /// Incremented when `LiteBox::stop()` completes successfully.
    /// Never decreases (monotonic counter).
    pub fn boxes_stopped_total(&self) -> u64 {
        self.storage.boxes_stopped.load(Ordering::Relaxed)
    }

    /// Number of currently running boxes.
    ///
    /// Calculated as: boxes_created - boxes_stopped - boxes_failed
    pub fn num_running_boxes(&self) -> u64 {
        let created = self.boxes_created_total();
        let stopped = self.boxes_stopped_total();
        let failed = self.boxes_failed_total();
        created.saturating_sub(stopped).saturating_sub(failed)
    }

    /// Total commands executed across all boxes.
    ///
    /// Incremented on every `LiteBox::exec()` call.
    /// Never decreases (monotonic counter).
    pub fn total_commands_executed(&self) -> u64 {
        self.storage.total_commands.load(Ordering::Relaxed)
    }

    /// Total command execution errors across all boxes.
    ///
    /// Incremented when `LiteBox::exec()` returns error.
    /// Never decreases (monotonic counter).
    pub fn total_exec_errors(&self) -> u64 {
        self.storage.total_exec_errors.load(Ordering::Relaxed)
    }

    /// Total warm pool hits (claimed warm VM admitted to Stage 2).
    ///
    /// Never decreases (monotonic counter).
    pub fn warm_pool_hits_total(&self) -> u64 {
        self.storage.warm_pool_hits.load(Ordering::Relaxed)
    }

    /// Total warm pool misses (eligible box fell back to cold boot because the
    /// image was uncached or no healthy idle carrier was available).
    ///
    /// Never decreases (monotonic counter).
    pub fn warm_pool_misses_total(&self) -> u64 {
        self.storage.warm_pool_misses.load(Ordering::Relaxed)
    }

    /// Total warm pool fallbacks (ineligible box bypassed the warm pool while
    /// the pool was enabled).
    ///
    /// Never decreases (monotonic counter).
    pub fn warm_pool_fallbacks_total(&self) -> u64 {
        self.storage.warm_pool_fallbacks.load(Ordering::Relaxed)
    }

    /// Current number of idle warm VMs held in the pool across all spec keys.
    ///
    /// Instantaneous gauge (may increase or decrease).
    pub fn warm_pool_size(&self) -> u64 {
        self.storage.warm_pool_size.load(Ordering::Relaxed)
    }

    /// Total warm VMs evicted due to TTL expiry, failed health probes,
    /// cross-bucket LRU capacity limits, or runtime shutdown draining.
    ///
    /// Never decreases (monotonic counter).
    pub fn warm_pool_evictions_total(&self) -> u64 {
        self.storage.warm_pool_evictions.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_num_running_boxes_calculation() {
        let storage = RuntimeMetricsStorage::new();
        let metrics = RuntimeMetrics::new(storage.clone());

        // Initially all counters are 0
        assert_eq!(metrics.num_running_boxes(), 0);

        // Create 5 boxes
        for _ in 0..5 {
            storage.boxes_created.fetch_add(1, Ordering::Relaxed);
        }
        assert_eq!(metrics.num_running_boxes(), 5);

        // Stop 2 boxes
        storage.boxes_stopped.fetch_add(1, Ordering::Relaxed);
        storage.boxes_stopped.fetch_add(1, Ordering::Relaxed);
        assert_eq!(metrics.num_running_boxes(), 3);

        // 1 box fails to start
        storage.boxes_created.fetch_add(1, Ordering::Relaxed);
        storage.boxes_failed.fetch_add(1, Ordering::Relaxed);
        assert_eq!(metrics.num_running_boxes(), 3);

        // Stop remaining boxes
        for _ in 0..3 {
            storage.boxes_stopped.fetch_add(1, Ordering::Relaxed);
        }
        assert_eq!(metrics.num_running_boxes(), 0);
    }

    #[test]
    fn test_num_running_boxes_saturating_sub() {
        let storage = RuntimeMetricsStorage::new();
        let metrics = RuntimeMetrics::new(storage.clone());

        // Edge case: more stopped than created (shouldn't happen, but test safety)
        storage.boxes_created.fetch_add(1, Ordering::Relaxed);
        storage.boxes_stopped.fetch_add(5, Ordering::Relaxed);

        // Should saturate to 0, not underflow
        assert_eq!(metrics.num_running_boxes(), 0);
    }

    #[test]
    fn test_boxes_stopped_total() {
        let storage = RuntimeMetricsStorage::new();
        let metrics = RuntimeMetrics::new(storage.clone());

        assert_eq!(metrics.boxes_stopped_total(), 0);

        storage.boxes_stopped.fetch_add(3, Ordering::Relaxed);
        assert_eq!(metrics.boxes_stopped_total(), 3);
    }

    #[test]
    fn test_warm_pool_storage_counters() {
        let storage = RuntimeMetricsStorage::new();
        let metrics = RuntimeMetrics::new(storage.clone());

        assert_eq!(metrics.warm_pool_hits_total(), 0);
        assert_eq!(metrics.warm_pool_misses_total(), 0);
        assert_eq!(metrics.warm_pool_fallbacks_total(), 0);
        assert_eq!(metrics.warm_pool_size(), 0);
        assert_eq!(metrics.warm_pool_evictions_total(), 0);

        storage.record_warm_pool_hit();
        storage.record_warm_pool_miss();
        storage.record_warm_pool_fallback();
        storage.set_warm_pool_size(3);
        storage.record_warm_pool_evictions(2);

        assert_eq!(metrics.warm_pool_hits_total(), 1);
        assert_eq!(metrics.warm_pool_misses_total(), 1);
        assert_eq!(metrics.warm_pool_fallbacks_total(), 1);
        assert_eq!(metrics.warm_pool_size(), 3);
        assert_eq!(metrics.warm_pool_evictions_total(), 2);

        // Gauge can decrease while monotonic counters keep accumulating.
        storage.set_warm_pool_size(1);
        storage.record_warm_pool_evictions(0);
        assert_eq!(metrics.warm_pool_size(), 1);
        assert_eq!(metrics.warm_pool_evictions_total(), 2);
    }
}
