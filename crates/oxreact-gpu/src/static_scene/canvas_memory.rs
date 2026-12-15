// SPDX-License-Identifier: MIT
//! Bookkeeping for canvas bitmaps on the GPU: their bytes in one window and
//! in the process, the budget those bytes share, and which canvases were
//! used least recently.
//!
//! Every window renders through the app's one device, so the budget and
//! the byte count are process-wide ([`Pool`]). Each window evicts only its
//! own canvases ([`CanvasMemory`]).

use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use oxreact_types::{DocumentId, NodeId};

pub(super) type CanvasKey = (DocumentId, NodeId);

const MIB: u64 = 1 << 20;

/// Overrides the canvas budget, in MiB.
pub const BUDGET_ENV: &str = "OXREACT_CANVAS_GPU_BUDGET_MB";

/// wgpu 30 does not report how much memory an adapter has, so the default
/// budget follows the adapter type. An out-of-memory failure lowers it to
/// what the device held when it failed ([`lowered_budget`]).
const DISCRETE_BUDGET: u64 = 1024 * MIB;
/// Integrated GPUs share system memory, and at display scale 2 every canvas
/// holds four times the pixels.
const INTEGRATED_BUDGET: u64 = 512 * MIB;
const OTHER_BUDGET: u64 = 256 * MIB;
/// An out-of-memory failure never lowers the budget below this.
const MIN_BUDGET: u64 = 64 * MIB;

/// Canvas bytes on the GPU across every window, and their budget.
#[derive(Debug)]
pub(super) struct Pool {
    used: AtomicU64,
    budget: AtomicU64,
}

impl Pool {
    pub fn new(budget: u64) -> Self {
        Self {
            used: AtomicU64::new(0),
            budget: AtomicU64::new(budget),
        }
    }

    /// The pool every window of this process shares. The first renderer's
    /// adapter sets its budget.
    pub fn shared(device_type: wgpu::DeviceType) -> Arc<Self> {
        static SHARED: OnceLock<Arc<Pool>> = OnceLock::new();
        SHARED
            .get_or_init(|| {
                let budget = budget_from_env(std::env::var(BUDGET_ENV).ok().as_deref())
                    .unwrap_or_else(|reason| {
                        eprintln!("oxreact-gpu: ignoring {BUDGET_ENV}: {reason}");
                        None
                    })
                    .unwrap_or_else(|| default_budget(device_type));
                Arc::new(Self::new(budget))
            })
            .clone()
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub fn budget(&self) -> u64 {
        self.budget.load(Ordering::Relaxed)
    }

    /// Lower the budget after an allocation failed while `used` bytes were
    /// on the GPU. Returns the new budget.
    pub fn lower_after_failure(&self, used: u64) -> u64 {
        // lowered_budget(budget, used) is min(budget, floor), so one
        // fetch_min applies it atomically.
        let floor = lowered_budget(u64::MAX, used);
        let previous = self.budget.fetch_min(floor, Ordering::Relaxed);
        lowered_budget(previous, used)
    }

    fn add(&self, bytes: u64) {
        self.used.fetch_add(bytes, Ordering::Relaxed);
    }

    fn sub(&self, bytes: u64) {
        let mut used = self.used.load(Ordering::Relaxed);
        while let Err(actual) = self.used.compare_exchange_weak(
            used,
            used.saturating_sub(bytes),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            used = actual;
        }
    }
}

/// The budget [`BUDGET_ENV`] asks for: `None` when it is unset or empty.
pub(super) fn budget_from_env(value: Option<&str>) -> Result<Option<u64>, String> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match value.parse::<u64>() {
        Ok(mib) if mib > 0 => mib
            .checked_mul(MIB)
            .map(Some)
            .ok_or_else(|| format!("{value} MiB is too large")),
        _ => Err(format!("expected a positive number of MiB, got {value:?}")),
    }
}

pub(super) fn default_budget(device_type: wgpu::DeviceType) -> u64 {
    match device_type {
        wgpu::DeviceType::DiscreteGpu => DISCRETE_BUDGET,
        wgpu::DeviceType::IntegratedGpu => INTEGRATED_BUDGET,
        _ => OTHER_BUDGET,
    }
}

/// Three quarters of what the device held when an allocation failed, never
/// above the current budget and never below [`MIN_BUDGET`] unless the
/// budget already was.
pub(super) fn lowered_budget(budget: u64, used: u64) -> u64 {
    (used / 4 * 3).max(MIN_BUDGET).min(budget)
}

/// How far to evict once the pool is over budget: down to three quarters of
/// it, so the next few canvases fit without another eviction.
pub(super) fn eviction_need(used: u64, budget: u64) -> Option<u64> {
    (used > budget).then(|| used - budget / 4 * 3)
}

/// Which canvases a pass may evict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Protect {
    /// Keep what the current and the previous frame used.
    Recent,
    /// After an allocation failed: keep only what the current frame used.
    Current,
}

/// One window's canvas bytes and use order.
#[derive(Debug)]
pub(super) struct CanvasMemory {
    pool: Arc<Pool>,
    resident: u64,
    /// Advances once per frame. A canvas last used at `clock` belongs to
    /// the current frame.
    clock: u64,
    uses: HashMap<CanvasKey, u64>,
    /// The clock at which a pass found nothing it could evict.
    exhausted: Option<u64>,
}

impl CanvasMemory {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            resident: 0,
            clock: 1,
            uses: HashMap::new(),
            exhausted: None,
        }
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// This window's canvas bytes on the GPU.
    pub fn resident(&self) -> u64 {
        self.resident
    }

    pub fn touch(&mut self, key: CanvasKey) {
        self.uses.insert(key, self.clock);
    }

    pub fn forget(&mut self, key: CanvasKey) {
        self.uses.remove(&key);
    }

    pub fn end_frame(&mut self) {
        self.clock += 1;
    }

    pub fn add(&mut self, bytes: u64) {
        self.resident += bytes;
        self.pool.add(bytes);
        self.exhausted = None;
    }

    pub fn sub(&mut self, bytes: u64) {
        let bytes = bytes.min(self.resident);
        self.resident -= bytes;
        self.pool.sub(bytes);
    }

    /// Bytes to evict now, or `None` while the pool is within budget or a
    /// pass this frame already found nothing to evict.
    pub fn need(&self) -> Option<u64> {
        if self.exhausted == Some(self.clock) {
            return None;
        }
        eviction_need(self.pool.used(), self.pool.budget())
    }

    /// Pick the least recently used of `candidates` (key and resident bytes)
    /// that `protect` allows, until they free at least `need` bytes or none
    /// is left.
    pub fn plan(
        &mut self,
        candidates: impl IntoIterator<Item = (CanvasKey, u64)>,
        need: u64,
        protect: Protect,
    ) -> Vec<CanvasKey> {
        let keep_from = match protect {
            Protect::Recent => self.clock - 1,
            Protect::Current => self.clock,
        };
        let mut eligible: Vec<_> = candidates
            .into_iter()
            .map(|(key, bytes)| (self.uses.get(&key).copied().unwrap_or(0), key, bytes))
            .filter(|&(used, _, _)| used < keep_from)
            .collect();
        eligible.sort_unstable_by_key(|&(used, key, _)| (used, key.0, key.1));
        let mut freed = 0;
        let victims: Vec<_> = eligible
            .into_iter()
            .take_while(|&(_, _, bytes)| {
                let more = freed < need;
                freed += bytes;
                more
            })
            .map(|(_, key, _)| key)
            .collect();
        if victims.is_empty() {
            self.exhausted = Some(self.clock);
        }
        victims
    }
}

impl Drop for CanvasMemory {
    fn drop(&mut self) {
        self.pool.sub(self.resident);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u32) -> CanvasKey {
        (DocumentId::ROOT, NodeId::from_raw(n))
    }

    #[test]
    fn the_budget_comes_from_the_environment_or_the_adapter_type() {
        assert_eq!(budget_from_env(None), Ok(None));
        assert_eq!(budget_from_env(Some(" ")), Ok(None));
        assert_eq!(budget_from_env(Some("300")), Ok(Some(300 * MIB)));
        assert_eq!(budget_from_env(Some(" 64\n")), Ok(Some(64 * MIB)));
        for bad in ["0", "-5", "1.5", "lots", "99999999999999999999"] {
            assert!(budget_from_env(Some(bad)).is_err(), "{bad}");
        }
        assert_eq!(
            default_budget(wgpu::DeviceType::DiscreteGpu),
            DISCRETE_BUDGET
        );
        assert_eq!(
            default_budget(wgpu::DeviceType::IntegratedGpu),
            INTEGRATED_BUDGET
        );
        assert_eq!(default_budget(wgpu::DeviceType::Cpu), OTHER_BUDGET);
        assert_eq!(default_budget(wgpu::DeviceType::Other), OTHER_BUDGET);
    }

    #[test]
    fn a_failure_lowers_the_budget_to_three_quarters_of_what_was_held() {
        assert_eq!(lowered_budget(1024 * MIB, 800 * MIB), 600 * MIB);
        // Never raised.
        assert_eq!(lowered_budget(512 * MIB, 2048 * MIB), 512 * MIB);
        // Never below the floor, unless the budget already was.
        assert_eq!(lowered_budget(1024 * MIB, 10 * MIB), MIN_BUDGET);
        assert_eq!(lowered_budget(32 * MIB, 10 * MIB), 32 * MIB);

        let pool = Pool::new(1024 * MIB);
        assert_eq!(pool.lower_after_failure(800 * MIB), 600 * MIB);
        assert_eq!(pool.budget(), 600 * MIB);
        assert_eq!(pool.lower_after_failure(900 * MIB), 600 * MIB);
    }

    #[test]
    fn eviction_starts_over_budget_and_frees_down_to_three_quarters() {
        assert_eq!(eviction_need(100, 100), None);
        assert_eq!(eviction_need(101, 100), Some(101 - 75));
        assert_eq!(eviction_need(400, 100), Some(325));
    }

    #[test]
    fn windows_share_the_pool_and_a_closed_window_gives_its_bytes_back() {
        let pool = Arc::new(Pool::new(100));
        let mut first = CanvasMemory::new(pool.clone());
        let mut second = CanvasMemory::new(pool.clone());
        first.add(60);
        second.add(50);
        assert_eq!(pool.used(), 110);
        assert_eq!(first.need(), Some(110 - 75));
        assert_eq!(second.need(), Some(110 - 75));
        second.sub(80);
        assert_eq!((second.resident(), pool.used()), (0, 60));
        second.add(20);
        drop(second);
        assert_eq!(pool.used(), 60);
        drop(first);
        assert_eq!(pool.used(), 0);
    }

    #[test]
    fn eviction_takes_the_least_recently_used_outside_the_last_two_frames() {
        let mut memory = CanvasMemory::new(Arc::new(Pool::new(0)));
        // Never used (resized and never drawn or shown) counts as oldest.
        memory.touch(key(1)); // frame 1
        memory.end_frame();
        memory.touch(key(2)); // frame 2
        memory.end_frame();
        memory.touch(key(3)); // frame 3: previous
        memory.end_frame();
        memory.touch(key(4)); // frame 4: current
        let all = [1, 2, 3, 4, 5].map(|n| (key(n), 10));
        assert_eq!(
            memory.plan(all, 25, Protect::Recent),
            [key(5), key(1), key(2)]
        );
        assert_eq!(memory.plan(all, 5, Protect::Recent), [key(5)]);
        assert_eq!(
            memory.plan(all, 1000, Protect::Current),
            [key(5), key(1), key(2), key(3)]
        );
        // Touching again moves a canvas to the back.
        memory.touch(key(1));
        assert_eq!(memory.plan(all, 1000, Protect::Recent), [key(5), key(2)]);
    }

    #[test]
    fn a_pass_that_finds_nothing_waits_for_the_next_frame_or_new_bytes() {
        let mut memory = CanvasMemory::new(Arc::new(Pool::new(10)));
        memory.add(40);
        memory.touch(key(1));
        assert_eq!(memory.need(), Some(40 - 6));
        assert!(memory.plan([(key(1), 40)], 34, Protect::Recent).is_empty());
        assert_eq!(memory.need(), None);
        memory.end_frame();
        assert_eq!(memory.need(), Some(34));
        assert!(memory.plan([(key(1), 40)], 34, Protect::Recent).is_empty());
        memory.add(1);
        assert_eq!(memory.need(), Some(35));
        memory.end_frame();
        memory.end_frame();
        assert_eq!(memory.plan([(key(1), 40)], 35, Protect::Recent), [key(1)]);
    }

    #[test]
    fn forgetting_a_canvas_drops_its_use() {
        let mut memory = CanvasMemory::new(Arc::new(Pool::new(0)));
        memory.touch(key(1));
        memory.end_frame();
        memory.end_frame();
        memory.forget(key(1));
        memory.touch(key(2));
        assert_eq!(
            memory.plan([(key(1), 1), (key(2), 1)], 10, Protect::Current),
            [key(1)]
        );
    }
}
